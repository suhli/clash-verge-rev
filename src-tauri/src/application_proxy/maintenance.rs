use super::transport;
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt as _, OsStringExt as _},
        io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_SERVICE_DOES_NOT_EXIST,
        ERROR_SERVICE_NOT_ACTIVE, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LocalFree, STILL_ACTIVE,
        WAIT_OBJECT_0,
    },
    Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES},
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING,
        MoveFileExW, OPEN_EXISTING,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
        },
        Services::{
            CloseServiceHandle, ControlService, DeleteService, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW,
            QueryServiceConfigW, QueryServiceStatusEx, SC_HANDLE, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO,
            SERVICE_CONTROL_STOP, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_STATUS, SERVICE_STATUS_PROCESS,
            SERVICE_STOP, SERVICE_STOPPED,
        },
        Threading::{
            CreateEventW, GetExitCodeProcess, GetProcessTimes, OpenEventW, OpenProcess,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW,
            TerminateProcess, WaitForSingleObject,
        },
    },
    UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE},
};

pub const MAINTENANCE_ARGUMENT: &str = "--application-proxy-maintenance";
pub const EXIT_REBOOT_REQUIRED: u8 = 30;

const WINDIVERT_SERVICE_NAME: &str = "WinDivert";
const MAINT_LOCK_FILENAME: &str = ".maintenance-lock";
const PENDING_REBOOT_FILENAME: &str = ".pending-reboot.json";
const SYNCHRONIZE: u32 = 0x0010_0000;
const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;
const DELETE_ACCESS: u32 = 0x0001_0000;

const GRACEFUL_PROCESS_WAIT: Duration = Duration::from_secs(8);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(200);
const KILL_RETRY_ROUNDS: usize = 3;
const KILL_EXIT_WAIT_MS: u32 = 3000;
const DRIVER_STOP_WAIT: Duration = Duration::from_secs(6);
const DRIVER_STOP_RETRIES: usize = 3;
const FILE_PROBE_RETRIES: usize = 5;
const FILE_PROBE_DELAY: Duration = Duration::from_millis(300);

const PROXYBRIDGE_RUNTIME_FILES: &[&str] = &[
    "ProxyBridgeCore.dll",
    "WinDivert.dll",
    "WinDivert64.sys",
    "WinDivert32.sys",
];

#[derive(Debug, Deserialize, Serialize)]
struct MaintenanceLock {
    owner_pid: u32,
    creation_time: u64,
}

#[derive(Debug, Deserialize, Serialize)]
struct PendingRebootManifest {
    files: BTreeMap<String, String>,
    reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DriverCleanupResult {
    NotInstalled,
    ForeignOwner {
        binary_path: String,
    },
    StoppedAndRemoved,
    Busy {
        state: u32,
        error_code: Option<i32>,
        detail: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SyncOutcome {
    Completed {
        replaced: Vec<String>,
        skipped: Vec<String>,
    },
    RebootRequired {
        deferred: Vec<String>,
        skipped: Vec<String>,
        reason: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum UninstallOutcome {
    Completed { removed: Vec<String> },
    RebootRequired { deferred: Vec<String>, reason: String },
}

struct MaintLogger {
    file: Option<fs::File>,
}

impl MaintLogger {
    fn new(path: Option<&Path>) -> Self {
        let file = path.and_then(|p| {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            OpenOptions::new().create(true).append(true).open(p).ok()
        });
        Self { file }
    }

    fn log(&mut self, msg: &str) {
        let line = format!("[proxybridge-maint] {msg}");
        println!("{line}");
        if let Some(file) = self.file.as_mut() {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn normalize_windows_path(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim().replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\??\") {
        s = rest.to_owned();
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_owned();
    }
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix(r"\systemroot\") {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        s = format!("{}\\{rest}", sys_root.trim_end_matches('\\'));
    } else if lower.starts_with(r"system32\") {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        s = format!("{}\\{s}", sys_root.trim_end_matches('\\'));
    }
    while s.contains(r"\\") {
        s = s.replace(r"\\", r"\");
    }
    s.trim_end_matches('\\').to_ascii_lowercase()
}

fn is_path_inside_dir(path: &Path, dir: &Path) -> bool {
    let norm_path = normalize_windows_path(&path.to_string_lossy());
    let norm_dir = normalize_windows_path(&dir.to_string_lossy());
    if norm_dir.is_empty() {
        return false;
    }
    norm_path == norm_dir || norm_path.starts_with(&format!("{norm_dir}\\"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WinDivertOwnership {
    OwnedCurrentInstall,
    OrphanedProxyBridgePath,
    ForeignOwner,
}

fn classify_windivert_ownership(
    service_binary_path: &str,
    install_dir: &Path,
    binary_exists_on_disk: bool,
) -> WinDivertOwnership {
    let norm_svc = normalize_windows_path(service_binary_path);
    let pb_dir = install_dir.join("resources").join("proxybridge");
    let expected_64 = normalize_windows_path(&pb_dir.join("WinDivert64.sys").to_string_lossy());
    let expected_32 = normalize_windows_path(&pb_dir.join("WinDivert32.sys").to_string_lossy());
    if norm_svc == expected_64 || norm_svc == expected_32 {
        return WinDivertOwnership::OwnedCurrentInstall;
    }
    let looks_like_clash_verge_pb = norm_svc.ends_with(r"\resources\proxybridge\windivert64.sys")
        || norm_svc.ends_with(r"\resources\proxybridge\windivert32.sys");
    if looks_like_clash_verge_pb && !binary_exists_on_disk {
        return WinDivertOwnership::OrphanedProxyBridgePath;
    }
    WinDivertOwnership::ForeignOwner
}

fn dir_hash_prefix(install_dir: &Path) -> String {
    let norm = normalize_windows_path(&install_dir.to_string_lossy());
    let digest = Sha256::digest(norm.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn maintenance_event_names(install_dir: &Path) -> [String; 2] {
    let id = dir_hash_prefix(install_dir);
    [
        format!(r"Global\ClashVerge-AppProxy-Maint-{id}"),
        format!(r"Local\ClashVerge-AppProxy-Maint-{id}"),
    ]
}

struct MaintenanceEventGuard {
    _handles: Vec<OwnedHandle>,
}

impl MaintenanceEventGuard {
    fn acquire(install_dir: &Path) -> Self {
        let mut handles = Vec::new();
        let mut descriptor = ptr::null_mut();
        // Grant owner/SYSTEM/Administrators full access and authenticated session users SYNCHRONIZE
        // so unelevated main app and elevated helper can both observe maintenance pause immediately.
        let sddl = wide("D:P(A;;GA;;;OW)(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100000;;;AU)");
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, ptr::null_mut())
        };
        let attrs = (ok != 0).then_some(SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        });
        for name in maintenance_event_names(install_dir) {
            let wide_name = wide(&name);
            let attrs_ptr = attrs.as_ref().map_or(ptr::null(), ptr::from_ref);
            let raw = unsafe { CreateEventW(attrs_ptr, 1, 1, wide_name.as_ptr()) };
            if !raw.is_null() {
                // SAFETY: `raw` is a newly created or opened event handle owned by this guard.
                handles.push(unsafe { OwnedHandle::from_raw_handle(raw) });
            }
        }
        if !descriptor.is_null() {
            unsafe { LocalFree(descriptor) };
        }
        Self { _handles: handles }
    }
}

fn is_named_event_signaled(name: &str) -> bool {
    let wide_name = wide(name);
    let raw = unsafe { OpenEventW(SYNCHRONIZE, 0, wide_name.as_ptr()) };
    if raw.is_null() {
        return false;
    }
    // SAFETY: `raw` is a valid event handle returned by `OpenEventW`.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    unsafe { WaitForSingleObject(handle.as_raw_handle() as HANDLE, 0) == WAIT_OBJECT_0 }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn query_process_creation_time(pid: u32) -> Option<u64> {
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a valid process handle returned by `OpenProcess`.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut exit_code = 0u32;
    if unsafe { GetExitCodeProcess(handle.as_raw_handle() as HANDLE, &mut exit_code) } == 0
        || exit_code != STILL_ACTIVE as u32
    {
        return None;
    }
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle() as HANDLE,
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return None;
    }
    Some(filetime_to_u64(creation))
}

fn is_process_instance_alive(pid: u32, expected_creation_time: u64) -> bool {
    if pid == 0 {
        return false;
    }
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        let err = io::Error::last_os_error();
        // ERROR_ACCESS_DENIED means the process still exists under a stricter token;
        // ERROR_INVALID_PARAMETER means the PID does not exist.
        return err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
    }
    // SAFETY: `raw` is a valid process handle returned by `OpenProcess`.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut exit_code = 0u32;
    if unsafe { GetExitCodeProcess(handle.as_raw_handle() as HANDLE, &mut exit_code) } == 0
        || exit_code != STILL_ACTIVE as u32
    {
        return false;
    }
    if expected_creation_time == 0 {
        return true;
    }
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle() as HANDLE,
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return true;
    }
    filetime_to_u64(creation) == expected_creation_time
}

fn maintenance_lock_path(install_dir: &Path) -> PathBuf {
    install_dir
        .join("resources")
        .join("proxybridge")
        .join(MAINT_LOCK_FILENAME)
}

fn pending_reboot_path(install_dir: &Path) -> PathBuf {
    install_dir
        .join("resources")
        .join("proxybridge")
        .join(PENDING_REBOOT_FILENAME)
}

fn write_maintenance_lock(install_dir: &Path, owner_pid: u32) {
    let creation_time = query_process_creation_time(owner_pid).unwrap_or(0);
    let path = maintenance_lock_path(install_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock = MaintenanceLock {
        owner_pid,
        creation_time,
    };
    if let Ok(bytes) = serde_json::to_vec(&lock) {
        let _ = fs::write(&path, bytes);
    }
}

fn clear_maintenance_lock(install_dir: &Path) {
    let _ = fs::remove_file(maintenance_lock_path(install_dir));
}

fn is_install_dir_maintenance_paused(install_dir: &Path) -> bool {
    for name in maintenance_event_names(install_dir) {
        if is_named_event_signaled(&name) {
            return true;
        }
    }
    let lock_path = maintenance_lock_path(install_dir);
    if let Ok(bytes) = fs::read(&lock_path)
        && let Ok(lock) = serde_json::from_slice::<MaintenanceLock>(&bytes)
    {
        return is_process_instance_alive(lock.owner_pid, lock.creation_time);
    }
    false
}

pub(super) fn is_current_install_maintenance_paused() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .is_some_and(|dir| is_install_dir_maintenance_paused(&dir))
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("Reading {} for SHA-256", path.display()))?;
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Checks `.pending-reboot.json` before starting ProxyBridge.
/// Once Windows completes the deferred renames after reboot and on-disk SHA-256 digests match,
/// the sentinel and leftover `.pending` files are cleaned up automatically.
fn check_pending_reboot_guard(install_dir: &Path) -> Result<()> {
    let sentinel = pending_reboot_path(install_dir);
    let bytes = match fs::read(&sentinel) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("Reading pending-reboot guard {}", sentinel.display()));
        }
    };
    let manifest: PendingRebootManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("Parsing pending-reboot guard {}", sentinel.display()))?;

    let mut mismatched = Vec::new();
    for (rel_path, expected_sha) in &manifest.files {
        let full_path = install_dir.join(rel_path);
        match sha256_file(&full_path) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected_sha) => {}
            _ => mismatched.push(rel_path.clone()),
        }
    }
    if mismatched.is_empty() {
        let _ = fs::remove_file(&sentinel);
        for rel_path in manifest.files.keys() {
            let pending = pending_file_path(&install_dir.join(rel_path));
            let _ = fs::remove_file(pending);
        }
        return Ok(());
    }
    bail!(
        "Windows reboot is required to finish updating ProxyBridge/WinDivert files ({}) before enabling application proxy ({})",
        mismatched.join(", "),
        manifest.reason
    );
}

pub(super) fn check_current_install_pending_reboot_guard() -> Result<()> {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    else {
        return Ok(());
    };
    check_pending_reboot_guard(&dir)
}

fn pending_file_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".pending");
    target.with_file_name(name)
}

fn backup_file_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    target.with_file_name(name)
}

fn temp_new_file_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    target.with_file_name(name)
}

const fn is_windivert_component(file_name: &str) -> bool {
    file_name.eq_ignore_ascii_case("WinDivert.dll")
        || file_name.eq_ignore_ascii_case("WinDivert64.sys")
        || file_name.eq_ignore_ascii_case("WinDivert32.sys")
}

fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a valid process handle returned by `OpenProcess`.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut buffer = vec![0u16; 32768];
    let mut len = buffer.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle.as_raw_handle() as HANDLE, 0, buffer.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    buffer.truncate(len as usize);
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buffer)))
}

fn find_processes_in_dir(install_dir: &Path, exclude_pids: &[u32]) -> Vec<(u32, PathBuf)> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return Vec::new();
    }
    // SAFETY: `snapshot` is a valid toolhelp snapshot handle.
    let snapshot_guard = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    let mut found = Vec::new();
    if unsafe { Process32FirstW(snapshot_guard.as_raw_handle() as HANDLE, &mut entry) } != 0 {
        loop {
            let pid = entry.th32ProcessID;
            if pid != 0
                && !exclude_pids.contains(&pid)
                && let Some(image) = query_process_image_path(pid)
                && is_path_inside_dir(&image, install_dir)
            {
                found.push((pid, image));
            }
            if unsafe { Process32NextW(snapshot_guard.as_raw_handle() as HANDLE, &mut entry) } == 0 {
                break;
            }
        }
    }
    found
}

struct CloseWindowCtx {
    pids: Vec<u32>,
}

unsafe extern "system" fn enum_close_windows(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
    let ctx = unsafe { &*(lparam as *const CloseWindowCtx) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid != 0 && ctx.pids.contains(&pid) {
        let _ = unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    }
    1
}

fn request_graceful_window_close(pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let ctx = CloseWindowCtx { pids: pids.to_vec() };
    unsafe {
        EnumWindows(Some(enum_close_windows), ptr::from_ref(&ctx) as LPARAM);
    }
}

fn cleanup_install_processes(install_dir: &Path, owner_pid: Option<u32>, logger: &mut MaintLogger) {
    let mut exclude = vec![std::process::id()];
    if let Some(pid) = owner_pid
        && pid != 0
    {
        exclude.push(pid);
    }

    let initial = find_processes_in_dir(install_dir, &exclude);
    if initial.is_empty() {
        logger.log("No running processes found under install directory.");
        return;
    }

    let pids: Vec<u32> = initial.iter().map(|(pid, _)| *pid).collect();
    for (pid, image) in &initial {
        logger.log(&format!(
            "Detected running instance process PID={pid}: {}",
            image.display()
        ));
    }
    request_graceful_window_close(&pids);

    let deadline = Instant::now() + GRACEFUL_PROCESS_WAIT;
    while Instant::now() < deadline {
        let alive = find_processes_in_dir(install_dir, &exclude);
        if alive.is_empty() && !transport::external_helper_alive() {
            logger.log("All install-directory processes exited gracefully.");
            return;
        }
        std::thread::sleep(PROCESS_POLL_INTERVAL);
    }

    for round in 1..=KILL_RETRY_ROUNDS {
        let remaining = find_processes_in_dir(install_dir, &exclude);
        if remaining.is_empty() {
            logger.log("All install-directory processes exited after retry.");
            return;
        }
        logger.log(&format!(
            "Graceful wait elapsed; terminating {} remaining install-directory process(es) (round {round}/{KILL_RETRY_ROUNDS})...",
            remaining.len()
        ));
        for (pid, image) in &remaining {
            let raw = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, *pid) };
            if raw.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32) {
                    logger.log(&format!(
                        "Failed to open PID={pid} ({}) for termination: {err} (os_error={:?})",
                        image.display(),
                        err.raw_os_error()
                    ));
                }
                continue;
            }
            // SAFETY: `raw` is a valid process handle returned by `OpenProcess`.
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            if unsafe { TerminateProcess(handle.as_raw_handle() as HANDLE, 1) } == 0 {
                let err = io::Error::last_os_error();
                logger.log(&format!(
                    "TerminateProcess failed for PID={pid} ({}): {err} (os_error={:?})",
                    image.display(),
                    err.raw_os_error()
                ));
            } else {
                let wait = unsafe { WaitForSingleObject(handle.as_raw_handle() as HANDLE, KILL_EXIT_WAIT_MS) };
                logger.log(&format!(
                    "Terminated PID={pid} ({}) wait_result={wait}",
                    image.display()
                ));
            }
        }
        std::thread::sleep(PROCESS_POLL_INTERVAL);
    }

    let stubborn = find_processes_in_dir(install_dir, &exclude);
    if !stubborn.is_empty() {
        let summary: Vec<String> = stubborn
            .iter()
            .map(|(pid, p)| format!("PID={pid} ({})", p.display()))
            .collect();
        logger.log(&format!(
            "WARNING: Some install-directory processes did not exit: {}",
            summary.join(", ")
        ));
    }
}

struct ScHandleGuard(SC_HANDLE);

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
}

fn query_service_binary_path(service: SC_HANDLE) -> Result<String> {
    let mut needed = 0u32;
    unsafe { QueryServiceConfigW(service, ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error()).context("QueryServiceConfigW size probe failed");
    }
    let mut buf = vec![0u8; needed as usize];
    let cfg_ptr = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    if unsafe { QueryServiceConfigW(service, cfg_ptr, needed, &mut needed) } == 0 {
        return Err(io::Error::last_os_error()).context("QueryServiceConfigW failed");
    }
    let binary_ptr = unsafe { (*cfg_ptr).lpBinaryPathName };
    if binary_ptr.is_null() {
        return Ok(String::new());
    }
    let mut len = 0usize;
    while unsafe { *binary_ptr.add(len) } != 0 {
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(binary_ptr, len) };
    Ok(std::ffi::OsString::from_wide(slice).to_string_lossy().into_owned())
}

fn query_service_state(service: SC_HANDLE) -> Result<u32> {
    let mut ssp: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
    let mut needed = 0u32;
    if unsafe {
        QueryServiceStatusEx(
            service,
            SC_STATUS_PROCESS_INFO,
            ptr::from_mut(&mut ssp).cast::<u8>(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("QueryServiceStatusEx failed");
    }
    Ok(ssp.dwCurrentState)
}

fn probe_file_writable_exclusively(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let wide_path = wide(path);
    let raw = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_WRITE_ACCESS | DELETE_ACCESS,
            FILE_SHARE_NONE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    unsafe { CloseHandle(raw) };
    Ok(())
}

fn schedule_move_on_reboot(source: &Path, target: Option<&Path>) -> io::Result<()> {
    let wide_src = wide(source);
    let wide_dst = target.map(wide);
    let dst_ptr = wide_dst.as_ref().map_or(ptr::null(), Vec::as_ptr);
    let flags = if target.is_some() {
        MOVEFILE_DELAY_UNTIL_REBOOT | MOVEFILE_REPLACE_EXISTING
    } else {
        MOVEFILE_DELAY_UNTIL_REBOOT
    };
    if unsafe { MoveFileExW(wide_src.as_ptr(), dst_ptr, flags) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

trait MaintenanceOps {
    fn stop_owned_windivert(
        &mut self,
        install_dir: &Path,
        delete_service: bool,
        logger: &mut MaintLogger,
    ) -> DriverCleanupResult;
    fn probe_writable(&mut self, path: &Path) -> io::Result<()>;
    fn schedule_replace_on_reboot(&mut self, pending: &Path, target: &Path) -> io::Result<()>;
    fn schedule_delete_on_reboot(&mut self, target: &Path) -> io::Result<()>;
    fn sleep(&mut self, duration: Duration);
}

struct LiveMaintenanceOps;

impl MaintenanceOps for LiveMaintenanceOps {
    fn stop_owned_windivert(
        &mut self,
        install_dir: &Path,
        delete_service: bool,
        logger: &mut MaintLogger,
    ) -> DriverCleanupResult {
        let scm_raw = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
        if scm_raw.is_null() {
            let err = io::Error::last_os_error();
            logger.log(&format!(
                "OpenSCManagerW failed: {err} (os_error={:?})",
                err.raw_os_error()
            ));
            return DriverCleanupResult::Busy {
                state: 0,
                error_code: err.raw_os_error(),
                detail: format!("OpenSCManagerW failed: {err}"),
            };
        }
        let _scm = ScHandleGuard(scm_raw);
        let svc_name = wide(WINDIVERT_SERVICE_NAME);
        // Open read-only first to verify ownership before requesting STOP/DELETE rights.
        let query_raw =
            unsafe { OpenServiceW(scm_raw, svc_name.as_ptr(), SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS) };
        if query_raw.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
                logger.log("WinDivert service is not registered.");
                return DriverCleanupResult::NotInstalled;
            }
            logger.log(&format!(
                "OpenServiceW(WinDivert, QUERY) failed: {err} (os_error={:?})",
                err.raw_os_error()
            ));
            return DriverCleanupResult::Busy {
                state: 0,
                error_code: err.raw_os_error(),
                detail: format!("OpenServiceW(WinDivert, QUERY) failed: {err}"),
            };
        }
        let query_svc = ScHandleGuard(query_raw);

        let binary_path = match query_service_binary_path(query_raw) {
            Ok(p) => p,
            Err(err) => {
                logger.log(&format!("Failed to query WinDivert binary path: {err:#}"));
                return DriverCleanupResult::Busy {
                    state: 0,
                    error_code: None,
                    detail: format!("QueryServiceConfigW(WinDivert) failed: {err:#}"),
                };
            }
        };

        let norm_disk_path = normalize_windows_path(&binary_path);
        let exists_on_disk = !norm_disk_path.is_empty() && Path::new(&norm_disk_path).exists();
        match classify_windivert_ownership(&binary_path, install_dir, exists_on_disk) {
            WinDivertOwnership::ForeignOwner => {
                logger.log(&format!(
                    "WinDivert service belongs to another active installation ('{binary_path}'); skipping stop/delete."
                ));
                return DriverCleanupResult::ForeignOwner { binary_path };
            }
            WinDivertOwnership::OwnedCurrentInstall => {
                logger.log(&format!(
                    "WinDivert service is owned by this installation ('{binary_path}'); stopping..."
                ));
            }
            WinDivertOwnership::OrphanedProxyBridgePath => {
                logger.log(&format!(
                    "WinDivert service points to a removed Clash Verge ProxyBridge path ('{binary_path}'); stopping orphaned driver..."
                ));
            }
        }
        drop(query_svc);

        let control_access = SERVICE_QUERY_STATUS | SERVICE_STOP | DELETE_ACCESS;
        let svc_raw = unsafe { OpenServiceW(scm_raw, svc_name.as_ptr(), control_access) };
        if svc_raw.is_null() {
            let err = io::Error::last_os_error();
            logger.log(&format!(
                "OpenServiceW(WinDivert, STOP|DELETE) failed: {err} (os_error={:?})",
                err.raw_os_error()
            ));
            return DriverCleanupResult::Busy {
                state: 0,
                error_code: err.raw_os_error(),
                detail: format!("OpenServiceW(WinDivert, STOP|DELETE) failed: {err}"),
            };
        }
        let _svc = ScHandleGuard(svc_raw);

        let mut last_state = 0u32;
        let mut last_err_code = None;
        let mut stopped = false;

        for attempt in 1..=DRIVER_STOP_RETRIES {
            match query_service_state(svc_raw) {
                Ok(SERVICE_STOPPED) => {
                    stopped = true;
                    break;
                }
                Ok(st) => last_state = st,
                Err(err) => {
                    logger.log(&format!("QueryServiceStatusEx failed: {err:#}"));
                }
            }

            let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
            if unsafe { ControlService(svc_raw, SERVICE_CONTROL_STOP, &mut status) } == 0 {
                let err = io::Error::last_os_error();
                last_err_code = err.raw_os_error();
                if err.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE as i32) {
                    stopped = true;
                    break;
                }
                logger.log(&format!(
                    "ControlService(WinDivert, STOP) attempt {attempt}/{DRIVER_STOP_RETRIES} returned: {err} (os_error={last_err_code:?})"
                ));
            }

            let wait_deadline = Instant::now() + (DRIVER_STOP_WAIT / DRIVER_STOP_RETRIES as u32);
            while Instant::now() < wait_deadline {
                if let Ok(st) = query_service_state(svc_raw) {
                    last_state = st;
                    if st == SERVICE_STOPPED {
                        stopped = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            if stopped {
                break;
            }
        }

        if !stopped {
            logger.log(&format!(
                "WinDivert service did not reach SERVICE_STOPPED (state={last_state}, os_error={last_err_code:?}); another process may still hold a WinDivert handle."
            ));
            return DriverCleanupResult::Busy {
                state: last_state,
                error_code: last_err_code,
                detail: format!(
                    "WinDivert service (path='{binary_path}') stayed in state {last_state} (os_error={last_err_code:?})"
                ),
            };
        }

        if delete_service {
            if unsafe { DeleteService(svc_raw) } == 0 {
                let err = io::Error::last_os_error();
                logger.log(&format!(
                    "DeleteService(WinDivert) returned: {err} (os_error={:?})",
                    err.raw_os_error()
                ));
            } else {
                logger.log("WinDivert service stopped and removed cleanly.");
            }
        } else {
            logger.log("WinDivert service stopped cleanly.");
        }

        // Wait briefly for the Windows kernel/filesystem to release the backing .sys mapping.
        let sys_path = install_dir
            .join("resources")
            .join("proxybridge")
            .join("WinDivert64.sys");
        if sys_path.exists() {
            for _ in 0..10 {
                if probe_file_writable_exclusively(&sys_path).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }

        DriverCleanupResult::StoppedAndRemoved
    }

    fn probe_writable(&mut self, path: &Path) -> io::Result<()> {
        probe_file_writable_exclusively(path)
    }

    fn schedule_replace_on_reboot(&mut self, pending: &Path, target: &Path) -> io::Result<()> {
        schedule_move_on_reboot(pending, Some(target))
    }

    fn schedule_delete_on_reboot(&mut self, target: &Path) -> io::Result<()> {
        schedule_move_on_reboot(target, None)
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Clone, Debug)]
struct PlannedFile {
    rel_path: String,
    source: PathBuf,
    target: PathBuf,
    staged_sha: String,
    needs_replace: bool,
}

fn collect_planned_files(install_dir: &Path, stage_dir: &Path, main_exe: Option<&Path>) -> Result<Vec<PlannedFile>> {
    let mut items = Vec::new();
    if let Some(exe_src) = main_exe {
        let staged_sha = sha256_file(exe_src)?;
        let target = install_dir.join("clash-verge.exe");
        let needs_replace = sha256_file(&target).map_or(true, |cur| !cur.eq_ignore_ascii_case(&staged_sha));
        items.push(PlannedFile {
            rel_path: "clash-verge.exe".into(),
            source: exe_src.to_path_buf(),
            target,
            staged_sha,
            needs_replace,
        });
    }

    if stage_dir.exists() {
        let mut entries: Vec<PathBuf> = fs::read_dir(stage_dir)
            .with_context(|| format!("Reading stage dir {}", stage_dir.display()))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.is_file())
            .collect();
        entries.sort();
        for src in entries {
            let Some(file_name) = src.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            let staged_sha = sha256_file(&src)?;
            let rel_path = format!(r"resources\proxybridge\{file_name}");
            let target = install_dir.join(&rel_path);
            let needs_replace = sha256_file(&target).map_or(true, |cur| !cur.eq_ignore_ascii_case(&staged_sha));
            items.push(PlannedFile {
                rel_path,
                source: src,
                target,
                staged_sha,
                needs_replace,
            });
        }
    }

    Ok(items)
}

fn sync_files_with_ops<O: MaintenanceOps>(
    install_dir: &Path,
    stage_dir: &Path,
    main_exe: Option<&Path>,
    ops: &mut O,
    logger: &mut MaintLogger,
) -> Result<SyncOutcome> {
    let planned = collect_planned_files(install_dir, stage_dir, main_exe)?;
    let mut skipped = Vec::new();
    let mut to_replace = Vec::new();

    for item in planned {
        if item.needs_replace {
            logger.log(&format!(
                "File changed or missing: {} (target sha256={})",
                item.rel_path, item.staged_sha
            ));
            to_replace.push(item);
        } else {
            logger.log(&format!(
                "File unchanged (SHA-256 identical), skipping overwrite: {}",
                item.rel_path
            ));
            skipped.push(item.rel_path);
        }
    }

    if to_replace.is_empty() {
        let _ = fs::remove_file(pending_reboot_path(install_dir));
        return Ok(SyncOutcome::Completed {
            replaced: Vec::new(),
            skipped,
        });
    }

    let windivert_changed = to_replace.iter().any(|item| {
        item.target
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(is_windivert_component)
    });
    if windivert_changed {
        logger.log("WinDivert component version changed; ensuring owned WinDivert driver is stopped before preflight.");
        let driver_res = ops.stop_owned_windivert(install_dir, true, logger);
        logger.log(&format!("Pre-sync WinDivert driver status: {driver_res:?}"));
    }

    // Preflight: verify every changed target file is writable before modifying ANY file so we never
    // leave a half-updated or mixed-version ProxyBridge/WinDivert state.
    let mut locked: Vec<(String, io::Error)> = Vec::new();
    for attempt in 1..=FILE_PROBE_RETRIES {
        locked.clear();
        for item in &to_replace {
            if let Err(err) = ops.probe_writable(&item.target) {
                locked.push((item.rel_path.clone(), err));
            }
        }
        if locked.is_empty() {
            break;
        }
        logger.log(&format!(
            "Preflight lock check attempt {attempt}/{FILE_PROBE_RETRIES} found {} locked file(s): {}",
            locked.len(),
            locked
                .iter()
                .map(|(p, e)| format!("{p} ({e}, os_error={:?})", e.raw_os_error()))
                .collect::<Vec<_>>()
                .join("; ")
        ));
        if attempt < FILE_PROBE_RETRIES {
            ops.sleep(FILE_PROBE_DELAY);
        }
    }

    if !locked.is_empty() {
        // Schedule ALL changed files atomically for reboot replacement and write the compatibility
        // sentinel so Clash Verge will not run mixed old/new ProxyBridge/WinDivert versions before reboot.
        let lock_reason = locked
            .iter()
            .map(|(p, e)| format!("{p}: {e} (code={:?})", e.raw_os_error()))
            .collect::<Vec<_>>()
            .join("; ");
        let mut manifest_files = BTreeMap::new();
        let mut deferred = Vec::new();
        for item in &to_replace {
            if let Some(parent) = item.target.parent() {
                fs::create_dir_all(parent).with_context(|| format!("Creating directory {}", parent.display()))?;
            }
            let pending = pending_file_path(&item.target);
            fs::copy(&item.source, &pending).with_context(|| {
                format!(
                    "Staging pending reboot file {} -> {}",
                    item.source.display(),
                    pending.display()
                )
            })?;
            ops.schedule_replace_on_reboot(&pending, &item.target)
                .with_context(|| {
                    format!(
                        "Scheduling MoveFileExW reboot replacement {} -> {}",
                        pending.display(),
                        item.target.display()
                    )
                })?;
            logger.log(&format!(
                "Scheduled reboot replacement: {} -> {}",
                pending.display(),
                item.target.display()
            ));
            manifest_files.insert(item.rel_path.clone(), item.staged_sha.clone());
            deferred.push(item.rel_path.clone());
        }
        let sentinel = pending_reboot_path(install_dir);
        if let Some(parent) = sentinel.parent() {
            fs::create_dir_all(parent)?;
        }
        let manifest = PendingRebootManifest {
            files: manifest_files,
            reason: lock_reason.clone(),
        };
        fs::write(&sentinel, serde_json::to_vec_pretty(&manifest)?)
            .with_context(|| format!("Writing pending-reboot guard {}", sentinel.display()))?;
        return Ok(SyncOutcome::RebootRequired {
            deferred,
            skipped,
            reason: lock_reason,
        });
    }

    // Phase 1: Stage `.new` copies and verify digests before touching any installed target.
    let mut staged_new = Vec::with_capacity(to_replace.len());
    for item in &to_replace {
        if let Some(parent) = item.target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("Creating directory {}", parent.display()))?;
        }
        let new_path = temp_new_file_path(&item.target);
        if let Err(err) = fs::copy(&item.source, &new_path) {
            for p in &staged_new {
                let _ = fs::remove_file(p);
            }
            return Err(err).with_context(|| format!("Copying {} to {}", item.source.display(), new_path.display()));
        }
        staged_new.push(new_path);
    }

    // Phase 2: Transactional swap with automatic rollback from `.bak` on any failure.
    let mut swapped: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let swap_result: Result<()> = (|| {
        for (item, new_path) in to_replace.iter().zip(&staged_new) {
            let bak_path = if item.target.exists() {
                let bak = backup_file_path(&item.target);
                let _ = fs::remove_file(&bak);
                fs::rename(&item.target, &bak).with_context(|| {
                    format!(
                        "Backing up {} -> {} before replacement",
                        item.target.display(),
                        bak.display()
                    )
                })?;
                Some(bak)
            } else {
                None
            };
            if let Err(err) = fs::rename(new_path, &item.target) {
                if let Some(bak) = &bak_path {
                    let _ = fs::rename(bak, &item.target);
                }
                return Err(err)
                    .with_context(|| format!("Moving staged {} -> {}", new_path.display(), item.target.display()));
            }
            swapped.push((item.target.clone(), bak_path));
        }
        Ok(())
    })();

    if let Err(err) = swap_result {
        logger.log(&format!(
            "Replacement failed mid-transaction ({err:#}); rolling back {} file(s)...",
            swapped.len()
        ));
        for (target, bak_opt) in swapped.into_iter().rev() {
            let _ = fs::remove_file(&target);
            if let Some(bak) = bak_opt {
                let _ = fs::rename(&bak, &target);
            }
        }
        for p in &staged_new {
            let _ = fs::remove_file(p);
        }
        return Err(err);
    }

    // Phase 3: Clean backups and verify final digests.
    for (_, bak_opt) in swapped {
        if let Some(bak) = bak_opt {
            let _ = fs::remove_file(bak);
        }
    }
    let _ = fs::remove_file(pending_reboot_path(install_dir));
    let mut replaced = Vec::with_capacity(to_replace.len());
    for item in &to_replace {
        let _ = fs::remove_file(pending_file_path(&item.target));
        let final_sha = sha256_file(&item.target)?;
        if !final_sha.eq_ignore_ascii_case(&item.staged_sha) {
            bail!(
                "SHA-256 verification failed after replacing {}: expected {}, got {}",
                item.rel_path,
                item.staged_sha,
                final_sha
            );
        }
        replaced.push(item.rel_path.clone());
    }

    Ok(SyncOutcome::Completed { replaced, skipped })
}

fn cleanup_uninstall_with_ops<O: MaintenanceOps>(
    install_dir: &Path,
    keep_proxybridge: bool,
    ops: &mut O,
    logger: &mut MaintLogger,
) -> Result<UninstallOutcome> {
    let driver_res = ops.stop_owned_windivert(install_dir, !keep_proxybridge, logger);
    logger.log(&format!("Uninstall WinDivert driver cleanup: {driver_res:?}"));

    clear_maintenance_lock(install_dir);
    if keep_proxybridge {
        logger.log("Preserving resources\\proxybridge files for in-place upgrade.");
        return Ok(UninstallOutcome::Completed { removed: Vec::new() });
    }

    let pb_dir = install_dir.join("resources").join("proxybridge");
    let _ = fs::remove_file(pending_reboot_path(install_dir));
    if !pb_dir.exists() {
        return Ok(UninstallOutcome::Completed { removed: Vec::new() });
    }

    // Clean any temporary staging/backup/pending files first.
    if let Ok(entries) = fs::read_dir(&pb_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(ext) = path.extension().and_then(OsStr::to_str)
                && (ext.eq_ignore_ascii_case("pending")
                    || ext.eq_ignore_ascii_case("bak")
                    || ext.eq_ignore_ascii_case("new"))
            {
                let _ = fs::remove_file(&path);
            }
        }
    }

    let mut removed = Vec::new();
    let mut deferred = Vec::new();
    let mut reasons = Vec::new();

    for name in PROXYBRIDGE_RUNTIME_FILES {
        let path = pb_dir.join(name);
        if !path.exists() {
            continue;
        }
        let mut deleted = false;
        let mut last_err = None;
        for attempt in 1..=FILE_PROBE_RETRIES {
            match fs::remove_file(&path) {
                Ok(()) => {
                    deleted = true;
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    deleted = true;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt < FILE_PROBE_RETRIES {
                        ops.sleep(FILE_PROBE_DELAY);
                    }
                }
            }
        }
        if deleted {
            removed.push((*name).to_owned());
            logger.log(&format!("Removed {}", path.display()));
        } else if let Some(err) = last_err {
            logger.log(&format!(
                "Could not delete {} immediately ({err}, os_error={:?}); scheduling delete on reboot.",
                path.display(),
                err.raw_os_error()
            ));
            ops.schedule_delete_on_reboot(&path)
                .with_context(|| format!("Scheduling reboot delete for {}", path.display()))?;
            deferred.push((*name).to_owned());
            reasons.push(format!("{name}: {err} (code={:?})", err.raw_os_error()));
        }
    }

    let _ = fs::remove_dir(&pb_dir);
    if !deferred.is_empty() {
        return Ok(UninstallOutcome::RebootRequired {
            deferred,
            reason: reasons.join("; "),
        });
    }
    Ok(UninstallOutcome::Completed { removed })
}

fn parse_arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find_map(|pair| (pair[0] == flag).then(|| pair[1].clone()))
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

pub fn run_maintenance_cli() -> Option<ExitCode> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(MAINTENANCE_ARGUMENT) {
        return None;
    }

    let subcmd = args.get(2).map_or("", String::as_str);
    let install_dir = parse_arg_value(&args, "--install-dir").map(PathBuf::from);
    let log_path = parse_arg_value(&args, "--log-file").map(PathBuf::from);
    let mut logger = MaintLogger::new(log_path.as_deref());

    let Some(install_dir) = install_dir else {
        logger.log("Missing required --install-dir argument.");
        return Some(ExitCode::from(1));
    };

    let code = match subcmd {
        "prepare-cleanup" => {
            let owner_pid = parse_arg_value(&args, "--owner-pid").and_then(|v| v.parse::<u32>().ok());
            let _event_guard = MaintenanceEventGuard::acquire(&install_dir);
            if let Some(pid) = owner_pid {
                write_maintenance_lock(&install_dir, pid);
            }
            logger.log(&format!(
                "Starting prepare-cleanup for {} (owner_pid={owner_pid:?})",
                install_dir.display()
            ));
            let mut ops = LiveMaintenanceOps;
            cleanup_install_processes(&install_dir, owner_pid, &mut logger);
            let driver_res = ops.stop_owned_windivert(&install_dir, true, &mut logger);
            logger.log(&format!("prepare-cleanup completed (driver={driver_res:?})."));
            ExitCode::SUCCESS
        }
        "sync-files" => {
            let stage_dir = parse_arg_value(&args, "--stage-dir")
                .map_or_else(|| PathBuf::from("__missing_stage_dir__"), PathBuf::from);
            let main_exe = parse_arg_value(&args, "--main-exe").map(PathBuf::from);
            let _event_guard = MaintenanceEventGuard::acquire(&install_dir);
            let mut ops = LiveMaintenanceOps;
            match sync_files_with_ops(&install_dir, &stage_dir, main_exe.as_deref(), &mut ops, &mut logger) {
                Ok(SyncOutcome::Completed { replaced, skipped }) => {
                    logger.log(&format!(
                        "sync-files succeeded: replaced={replaced:?}, skipped={skipped:?}"
                    ));
                    ExitCode::SUCCESS
                }
                Ok(SyncOutcome::RebootRequired {
                    deferred,
                    skipped,
                    reason,
                }) => {
                    logger.log(&format!(
                        "sync-files requires reboot: deferred={deferred:?}, skipped={skipped:?}, reason={reason}"
                    ));
                    ExitCode::from(EXIT_REBOOT_REQUIRED)
                }
                Err(err) => {
                    logger.log(&format!("sync-files FAILED: {err:#}"));
                    ExitCode::from(1)
                }
            }
        }
        "cleanup-uninstall" => {
            let owner_pid = parse_arg_value(&args, "--owner-pid").and_then(|v| v.parse::<u32>().ok());
            let keep_proxybridge = has_flag(&args, "--keep-proxybridge");
            let _event_guard = MaintenanceEventGuard::acquire(&install_dir);
            if let Some(pid) = owner_pid {
                write_maintenance_lock(&install_dir, pid);
            }
            logger.log(&format!(
                "Starting cleanup-uninstall for {} (keep_proxybridge={keep_proxybridge})",
                install_dir.display()
            ));
            let mut ops = LiveMaintenanceOps;
            cleanup_install_processes(&install_dir, owner_pid, &mut logger);
            match cleanup_uninstall_with_ops(&install_dir, keep_proxybridge, &mut ops, &mut logger) {
                Ok(UninstallOutcome::Completed { removed }) => {
                    logger.log(&format!("cleanup-uninstall succeeded: removed={removed:?}"));
                    ExitCode::SUCCESS
                }
                Ok(UninstallOutcome::RebootRequired { deferred, reason }) => {
                    logger.log(&format!(
                        "cleanup-uninstall requires reboot: deferred={deferred:?}, reason={reason}"
                    ));
                    ExitCode::from(EXIT_REBOOT_REQUIRED)
                }
                Err(err) => {
                    logger.log(&format!("cleanup-uninstall FAILED: {err:#}"));
                    ExitCode::from(1)
                }
            }
        }
        "release-lock" => {
            clear_maintenance_lock(&install_dir);
            ExitCode::SUCCESS
        }
        other => {
            logger.log(&format!("Unknown maintenance subcommand: {other}"));
            ExitCode::from(1)
        }
    };

    Some(code)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("clash-verge-maint-{label}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct MockOps {
        driver_result: Option<DriverCleanupResult>,
        driver_stop_calls: Vec<bool>,
        locked_files: BTreeSet<String>,
        unlock_after_probes: usize,
        probe_counts: BTreeMap<String, usize>,
        scheduled_replacements: Vec<(PathBuf, PathBuf)>,
        scheduled_deletes: Vec<PathBuf>,
    }

    impl MaintenanceOps for MockOps {
        fn stop_owned_windivert(
            &mut self,
            _install_dir: &Path,
            delete_service: bool,
            _logger: &mut MaintLogger,
        ) -> DriverCleanupResult {
            self.driver_stop_calls.push(delete_service);
            self.driver_result.clone().unwrap_or(DriverCleanupResult::NotInstalled)
        }

        fn probe_writable(&mut self, path: &Path) -> io::Result<()> {
            let key = path
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let count = self.probe_counts.entry(key.clone()).or_insert(0);
            *count += 1;
            if self.locked_files.contains(&key) && (self.unlock_after_probes == 0 || *count <= self.unlock_after_probes)
            {
                return Err(io::Error::from_raw_os_error(32)); // ERROR_SHARING_VIOLATION
            }
            Ok(())
        }

        fn schedule_replace_on_reboot(&mut self, pending: &Path, target: &Path) -> io::Result<()> {
            self.scheduled_replacements
                .push((pending.to_path_buf(), target.to_path_buf()));
            Ok(())
        }

        fn schedule_delete_on_reboot(&mut self, target: &Path) -> io::Result<()> {
            self.scheduled_deletes.push(target.to_path_buf());
            Ok(())
        }

        fn sleep(&mut self, _duration: Duration) {}
    }

    #[test]
    fn ownership_verification_distinguishes_owned_orphaned_and_foreign_windivert_paths() {
        let install_dir = Path::new(r"C:\Program Files\Clash Verge");
        assert_eq!(
            classify_windivert_ownership(
                r"\??\C:\Program Files\Clash Verge\resources\proxybridge\WinDivert64.sys",
                install_dir,
                true,
            ),
            WinDivertOwnership::OwnedCurrentInstall
        );
        // Even if the file was already removed by a prior uninstall, current install dir is still owned.
        assert_eq!(
            classify_windivert_ownership(
                r#""c:/program files/clash verge/resources/proxybridge/windivert64.sys""#,
                install_dir,
                false,
            ),
            WinDivertOwnership::OwnedCurrentInstall
        );
        // Leftover service pointing to another removed Clash Verge installation is safely classified as orphaned.
        assert_eq!(
            classify_windivert_ownership(
                r"\??\D:\OldClashVerge\resources\proxybridge\WinDivert64.sys",
                install_dir,
                false,
            ),
            WinDivertOwnership::OrphanedProxyBridgePath
        );
        // An existing file in another portable directory or third-party app MUST remain ForeignOwner.
        assert_eq!(
            classify_windivert_ownership(
                r"\??\D:\Portable\Clash-Verge\resources\proxybridge\WinDivert64.sys",
                install_dir,
                true,
            ),
            WinDivertOwnership::ForeignOwner
        );
        assert_eq!(
            classify_windivert_ownership(r"\??\C:\Tools\GoodbyeDPI\WinDivert64.sys", install_dir, false),
            WinDivertOwnership::ForeignOwner
        );
        assert_eq!(
            classify_windivert_ownership(r"\??\C:\Tools\GoodbyeDPI\WinDivert64.sys", install_dir, true),
            WinDivertOwnership::ForeignOwner
        );
    }

    #[test]
    fn sync_skips_identical_windivert_files_even_when_locked_and_replaces_only_changed_core() -> Result<()> {
        let tmp = TempDirGuard::new("skip-identical");
        let install = tmp.0.join("install");
        let stage = tmp.0.join("stage");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::create_dir_all(&stage)?;

        fs::write(pb.join("WinDivert64.sys"), b"windivert-2.2.2-sys")?;
        fs::write(pb.join("WinDivert.dll"), b"windivert-2.2.2-dll")?;
        fs::write(pb.join("ProxyBridgeCore.dll"), b"proxybridge-old")?;

        fs::write(stage.join("WinDivert64.sys"), b"windivert-2.2.2-sys")?;
        fs::write(stage.join("WinDivert.dll"), b"windivert-2.2.2-dll")?;
        fs::write(stage.join("ProxyBridgeCore.dll"), b"proxybridge-new")?;

        // Even if WinDivert64.sys is locked by an external consumer, identical SHA-256 must skip it!
        let mut ops = MockOps::default();
        ops.locked_files.insert("windivert64.sys".into());
        let mut logger = MaintLogger::new(None);

        let outcome = sync_files_with_ops(&install, &stage, None, &mut ops, &mut logger)?;
        assert_eq!(
            outcome,
            SyncOutcome::Completed {
                replaced: vec![r"resources\proxybridge\ProxyBridgeCore.dll".into()],
                skipped: vec![
                    r"resources\proxybridge\WinDivert.dll".into(),
                    r"resources\proxybridge\WinDivert64.sys".into(),
                ],
            }
        );
        assert!(
            ops.driver_stop_calls.is_empty(),
            "must not touch driver when WinDivert is unchanged"
        );
        assert_eq!(fs::read(pb.join("ProxyBridgeCore.dll"))?, b"proxybridge-new");
        assert_eq!(fs::read(pb.join("WinDivert64.sys"))?, b"windivert-2.2.2-sys");
        Ok(())
    }

    #[test]
    fn sync_windivert_version_upgrade_stops_driver_and_replaces_atomically_when_unlocked() -> Result<()> {
        let tmp = TempDirGuard::new("upgrade-windivert-ok");
        let install = tmp.0.join("install");
        let stage = tmp.0.join("stage");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::create_dir_all(&stage)?;

        fs::write(pb.join("WinDivert64.sys"), b"windivert-old-sys")?;
        fs::write(pb.join("WinDivert.dll"), b"windivert-old-dll")?;
        fs::write(stage.join("WinDivert64.sys"), b"windivert-new-sys")?;
        fs::write(stage.join("WinDivert.dll"), b"windivert-new-dll")?;

        let mut ops = MockOps {
            driver_result: Some(DriverCleanupResult::StoppedAndRemoved),
            unlock_after_probes: 2, // Simulates transient lock cleared on retry 3
            ..MockOps::default()
        };
        ops.locked_files.insert("windivert64.sys".into());
        let mut logger = MaintLogger::new(None);

        let outcome = sync_files_with_ops(&install, &stage, None, &mut ops, &mut logger)?;
        assert!(matches!(outcome, SyncOutcome::Completed { .. }));
        assert_eq!(ops.driver_stop_calls, vec![true]);
        assert_eq!(fs::read(pb.join("WinDivert64.sys"))?, b"windivert-new-sys");
        assert_eq!(fs::read(pb.join("WinDivert.dll"))?, b"windivert-new-dll");
        assert!(!pending_reboot_path(&install).exists());
        Ok(())
    }

    #[test]
    fn sync_defers_entire_changed_group_and_blocks_mixed_version_when_sys_stays_locked() -> Result<()> {
        let tmp = TempDirGuard::new("upgrade-windivert-locked");
        let install = tmp.0.join("install");
        let stage = tmp.0.join("stage");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::create_dir_all(&stage)?;

        fs::write(pb.join("WinDivert64.sys"), b"windivert-old-sys")?;
        fs::write(pb.join("WinDivert.dll"), b"windivert-old-dll")?;
        fs::write(pb.join("ProxyBridgeCore.dll"), b"core-old")?;

        fs::write(stage.join("WinDivert64.sys"), b"windivert-new-sys")?;
        fs::write(stage.join("WinDivert.dll"), b"windivert-new-dll")?;
        fs::write(stage.join("ProxyBridgeCore.dll"), b"core-new")?;

        let mut ops = MockOps {
            driver_result: Some(DriverCleanupResult::Busy {
                state: 4,
                error_code: Some(1051),
                detail: "external handle open".into(),
            }),
            ..MockOps::default()
        };
        ops.locked_files.insert("windivert64.sys".into());
        let mut logger = MaintLogger::new(None);

        let outcome = sync_files_with_ops(&install, &stage, None, &mut ops, &mut logger)?;
        assert!(matches!(outcome, SyncOutcome::RebootRequired { .. }));

        // Crucially, NONE of the live installed files were overwritten -> no mixed version!
        assert_eq!(fs::read(pb.join("WinDivert64.sys"))?, b"windivert-old-sys");
        assert_eq!(fs::read(pb.join("WinDivert.dll"))?, b"windivert-old-dll");
        assert_eq!(fs::read(pb.join("ProxyBridgeCore.dll"))?, b"core-old");
        assert_eq!(ops.scheduled_replacements.len(), 3);

        // Before reboot, pending-reboot guard MUST refuse to start ProxyBridge with mixed state.
        assert!(check_pending_reboot_guard(&install).is_err());

        // Simulate Windows Session Manager applying the deferred renames on reboot.
        for (pending, target) in &ops.scheduled_replacements {
            fs::rename(pending, target)?;
        }
        assert!(check_pending_reboot_guard(&install).is_ok());
        assert!(!pending_reboot_path(&install).exists());
        Ok(())
    }

    #[test]
    fn maintenance_pause_event_and_pid_lock_signal_and_auto_expire() {
        let tmp = TempDirGuard::new("maint-pause");
        assert!(!is_install_dir_maintenance_paused(&tmp.0));

        {
            let _guard = MaintenanceEventGuard::acquire(&tmp.0);
            assert!(is_install_dir_maintenance_paused(&tmp.0));
        }
        assert!(!is_install_dir_maintenance_paused(&tmp.0));

        // Live PID lock pauses maintenance; clearing or stale PID auto-expires.
        write_maintenance_lock(&tmp.0, std::process::id());
        assert!(is_install_dir_maintenance_paused(&tmp.0));
        clear_maintenance_lock(&tmp.0);
        assert!(!is_install_dir_maintenance_paused(&tmp.0));

        // Stale PID with mismatched creation time must NOT permanently pause auto-respawn.
        let lock_path = maintenance_lock_path(&tmp.0);
        fs::create_dir_all(lock_path.parent().expect("parent")).expect("mkdir");
        fs::write(
            &lock_path,
            serde_json::to_vec(&MaintenanceLock {
                owner_pid: std::process::id(),
                creation_time: 1, // impossible mismatch
            })
            .expect("serialize"),
        )
        .expect("write stale lock");
        assert!(!is_install_dir_maintenance_paused(&tmp.0));
    }

    #[test]
    fn uninstall_cleanup_preserves_files_on_upgrade_and_removes_on_full_uninstall() -> Result<()> {
        let tmp = TempDirGuard::new("uninstall");
        let install = tmp.0.join("install");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::write(pb.join("ProxyBridgeCore.dll"), b"core")?;
        fs::write(pb.join("WinDivert.dll"), b"dll")?;
        fs::write(pb.join("WinDivert64.sys"), b"sys")?;

        let mut ops = MockOps {
            driver_result: Some(DriverCleanupResult::StoppedAndRemoved),
            ..MockOps::default()
        };
        let mut logger = MaintLogger::new(None);

        // Upgrade mode preserves files for incoming installer SHA-256 comparison.
        let keep_res = cleanup_uninstall_with_ops(&install, true, &mut ops, &mut logger)?;
        assert_eq!(keep_res, UninstallOutcome::Completed { removed: Vec::new() });
        assert!(pb.join("WinDivert64.sys").exists());

        // Full uninstall removes all runtime files and stops/deletes owned driver.
        let full_res = cleanup_uninstall_with_ops(&install, false, &mut ops, &mut logger)?;
        assert!(matches!(full_res, UninstallOutcome::Completed { removed } if removed.len() == 3));
        assert!(!pb.join("WinDivert64.sys").exists());
        Ok(())
    }

    #[test]
    fn fresh_install_copies_main_exe_and_proxybridge_files_and_verifies_sha256() -> Result<()> {
        let tmp = TempDirGuard::new("fresh-install");
        let install = tmp.0.join("install");
        let stage = tmp.0.join("stage");
        let main_exe_src = tmp.0.join("clash-verge-maint.exe");
        fs::create_dir_all(&stage)?;
        fs::write(&main_exe_src, b"clash-verge-exe-v2.6.0")?;
        fs::write(stage.join("ProxyBridgeCore.dll"), b"core-v4.4.0")?;
        fs::write(stage.join("WinDivert.dll"), b"windivert-dll-2.2.2")?;
        fs::write(stage.join("WinDivert64.sys"), b"windivert-sys-2.2.2")?;

        let mut ops = MockOps::default();
        let mut logger = MaintLogger::new(None);
        let outcome = sync_files_with_ops(&install, &stage, Some(&main_exe_src), &mut ops, &mut logger)?;
        assert_eq!(
            outcome,
            SyncOutcome::Completed {
                replaced: vec![
                    "clash-verge.exe".into(),
                    r"resources\proxybridge\ProxyBridgeCore.dll".into(),
                    r"resources\proxybridge\WinDivert.dll".into(),
                    r"resources\proxybridge\WinDivert64.sys".into(),
                ],
                skipped: Vec::new(),
            }
        );
        assert_eq!(fs::read(install.join("clash-verge.exe"))?, b"clash-verge-exe-v2.6.0");
        assert_eq!(
            fs::read(install.join("resources").join("proxybridge").join("WinDivert64.sys"))?,
            b"windivert-sys-2.2.2"
        );
        Ok(())
    }

    #[test]
    fn uninstall_schedules_reboot_delete_when_windivert_file_is_os_locked() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt as _;

        let tmp = TempDirGuard::new("uninstall-locked");
        let install = tmp.0.join("install");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::write(pb.join("ProxyBridgeCore.dll"), b"core")?;
        fs::write(pb.join("WinDivert.dll"), b"dll")?;
        let sys_path = pb.join("WinDivert64.sys");
        fs::write(&sys_path, b"sys-locked")?;

        // Hold an exclusive Windows handle (share_mode=0) so fs::remove_file genuinely fails with OS sharing violation.
        let _exclusive_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&sys_path)?;

        let mut ops = MockOps {
            driver_result: Some(DriverCleanupResult::Busy {
                state: 4,
                error_code: Some(1051),
                detail: "external WinDivert handle open".into(),
            }),
            ..MockOps::default()
        };
        let mut logger = MaintLogger::new(None);

        let outcome = cleanup_uninstall_with_ops(&install, false, &mut ops, &mut logger)?;
        assert!(matches!(
            outcome,
            UninstallOutcome::RebootRequired { ref deferred, .. } if deferred == &vec!["WinDivert64.sys".to_owned()]
        ));
        assert_eq!(ops.scheduled_deletes, vec![sys_path]);
        assert!(!pb.join("ProxyBridgeCore.dll").exists());
        assert!(!pb.join("WinDivert.dll").exists());
        Ok(())
    }
}
