use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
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
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA,
        ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE, ERROR_SUCCESS,
        FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LocalFree, STILL_ACTIVE, WAIT_OBJECT_0,
    },
    Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES},
    Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
        },
        Registry::{HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_MULTI_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW},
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

const VERGE_SERVICE_NAME: &str = clash_verge_service_ipc::WINDOWS_SERVICE_NAME;
const WINDIVERT_SERVICE_NAME: &str = "WinDivert";
const LEGACY_MAINT_LOCK_FILENAME: &str = ".maintenance-lock";
const LEGACY_PENDING_REBOOT_FILENAME: &str = ".pending-reboot.json";
const SESSION_MANAGER_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager";
const PENDING_RENAME_VALUES: &[&str] = &["PendingFileRenameOperations", "PendingFileRenameOperations2"];
const SYNCHRONIZE: u32 = 0x0010_0000;
const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;
const DELETE_ACCESS: u32 = 0x0001_0000;

const GRACEFUL_PROCESS_WAIT: Duration = Duration::from_secs(8);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(200);
const KILL_RETRY_ROUNDS: usize = 3;
const KILL_EXIT_WAIT_MS: u32 = 3000;
const SERVICE_STOP_WAIT: Duration = Duration::from_secs(12);
const SERVICE_STOP_RETRIES: usize = 3;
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
struct LegacyPendingRebootManifest {
    files: BTreeMap<String, String>,
    reason: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServiceOwnership {
    OwnedCurrentInstall,
    ForeignOwner,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ServiceCleanupResult {
    NotInstalled,
    ForeignOwner {
        service: String,
        binary_path: String,
    },
    Stopped,
    StoppedAndDeleted,
    Failed {
        service: String,
        binary_path: Option<String>,
        state: u32,
        error_code: Option<i32>,
        detail: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingRenameEntry {
    source: String,
    destination: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SyncOutcome {
    Completed {
        replaced: Vec<String>,
        skipped: Vec<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum UninstallOutcome {
    Completed { removed: Vec<String> },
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
    // PendingFileRenameOperations marks MOVEFILE_REPLACE_EXISTING destinations with a leading '!'.
    if let Some(rest) = s.strip_prefix('!') {
        s = rest.trim().to_owned();
    }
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

fn extract_service_executable_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(after_quote) = trimmed.strip_prefix('"') {
        if let Some(end) = after_quote.find('"') {
            return after_quote[..end].to_owned();
        }
        return after_quote.to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    for ext in [".exe", ".sys"] {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(ext) {
            let end = search_from + pos + ext.len();
            let boundary = trimmed.as_bytes().get(end).copied();
            if boundary.is_none() || boundary.is_some_and(|b| b.is_ascii_whitespace()) {
                return trimmed[..end].to_owned();
            }
            search_from = end;
        }
    }
    trimmed.split_whitespace().next().unwrap_or("").to_owned()
}

fn is_path_inside_dir(path: &Path, dir: &Path) -> bool {
    let norm_path = normalize_windows_path(&path.to_string_lossy());
    let norm_dir = normalize_windows_path(&dir.to_string_lossy());
    if norm_dir.is_empty() {
        return false;
    }
    norm_path == norm_dir || norm_path.starts_with(&format!("{norm_dir}\\"))
}

fn is_raw_path_inside_dir(raw_path: &str, dir: &Path) -> bool {
    let norm_path = normalize_windows_path(raw_path);
    let norm_dir = normalize_windows_path(&dir.to_string_lossy());
    if norm_path.is_empty() || norm_dir.is_empty() {
        return false;
    }
    norm_path == norm_dir || norm_path.starts_with(&format!("{norm_dir}\\"))
}

/// Strict ownership verification for the `WinDivert` kernel driver service.
/// Only an exact match to `<install_dir>\resources\proxybridge\WinDivert{64,32}.sys` is owned
/// (including when `<install_dir>` was already emptied on disk, because SCM still stores the path).
/// Another installation directory or third-party driver is always classified as `ForeignOwner`.
fn classify_windivert_ownership(service_binary_path: &str, install_dir: &Path) -> ServiceOwnership {
    let norm_svc = normalize_windows_path(&extract_service_executable_path(service_binary_path));
    if norm_svc.is_empty() {
        return ServiceOwnership::ForeignOwner;
    }
    let pb_dir = install_dir.join("resources").join("proxybridge");
    let expected_64 = normalize_windows_path(&pb_dir.join("WinDivert64.sys").to_string_lossy());
    let expected_32 = normalize_windows_path(&pb_dir.join("WinDivert32.sys").to_string_lossy());
    if norm_svc == expected_64 || norm_svc == expected_32 {
        ServiceOwnership::OwnedCurrentInstall
    } else {
        ServiceOwnership::ForeignOwner
    }
}

fn managed_verge_service_binary_path() -> Option<PathBuf> {
    let program_data = std::env::var_os("ProgramData")?;
    Some(
        PathBuf::from(program_data)
            .join("clash-verge-service")
            .join("bin")
            .join("clash-verge-service.exe"),
    )
}

/// Ownership verification for `clash_verge_service`.
/// Matches either a service binary inside `<install_dir>` (legacy layout) or the standard
/// Clash Verge managed service binary (`%ProgramData%\clash-verge-service\bin\clash-verge-service.exe`).
fn classify_verge_service_ownership(
    service_binary_path: &str,
    install_dir: &Path,
    managed_service_bin: Option<&Path>,
) -> ServiceOwnership {
    let exe_path = extract_service_executable_path(service_binary_path);
    let norm_svc = normalize_windows_path(&exe_path);
    if norm_svc.is_empty() {
        return ServiceOwnership::ForeignOwner;
    }
    if is_raw_path_inside_dir(&exe_path, install_dir) {
        return ServiceOwnership::OwnedCurrentInstall;
    }
    if let Some(managed) = managed_service_bin {
        let norm_managed = normalize_windows_path(&managed.to_string_lossy());
        if !norm_managed.is_empty() && norm_svc == norm_managed {
            return ServiceOwnership::OwnedCurrentInstall;
        }
    }
    ServiceOwnership::ForeignOwner
}

fn parse_pending_rename_multi_sz(words: &[u16]) -> Vec<PendingRenameEntry> {
    let mut strings = Vec::new();
    let mut start = 0;
    while start < words.len() {
        let rel_end = words[start..].iter().position(|&w| w == 0);
        let end = rel_end.map_or(words.len(), |offset| start + offset);
        if start == end {
            // Double NUL terminates REG_MULTI_SZ; an empty destination entry in a pair has already been
            // pushed when `strings.len() % 2 == 1`, unless the double NUL ends the entire buffer.
            if strings.len() % 2 == 1 {
                strings.push(String::new());
                start = end + 1;
                continue;
            }
            break;
        }
        strings.push(OsString::from_wide(&words[start..end]).to_string_lossy().into_owned());
        start = end + 1;
    }

    let mut entries = Vec::new();
    let mut idx = 0;
    while idx < strings.len() {
        let src = strings[idx].clone();
        let dst = strings.get(idx + 1).cloned().unwrap_or_default();
        if !src.is_empty() {
            entries.push(PendingRenameEntry {
                source: src,
                destination: (!dst.is_empty()).then_some(dst),
            });
        }
        idx += 2;
    }
    entries
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { RegCloseKey(self.0) };
        }
    }
}

fn read_pending_rename_value(hkey: HKEY, value_name: &str) -> Result<Vec<PendingRenameEntry>> {
    let wide_name = wide(value_name);
    let mut reg_type = 0u32;
    let mut byte_len = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            wide_name.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            ptr::null_mut(),
            &mut byte_len,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(Vec::new());
    }
    if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
        bail!("RegQueryValueExW({value_name}) failed with Win32 error {status}");
    }
    if byte_len == 0 {
        return Ok(Vec::new());
    }
    if reg_type != REG_MULTI_SZ {
        bail!("Unexpected registry type {reg_type} for {value_name} (expected REG_MULTI_SZ)");
    }

    let mut buf = vec![0u8; byte_len as usize];
    let mut actual_len = byte_len;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            wide_name.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            buf.as_mut_ptr(),
            &mut actual_len,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("RegQueryValueExW({value_name}) read failed with Win32 error {status}");
    }
    buf.truncate(actual_len as usize);
    let words: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&chunk| u16::from_le_bytes(chunk))
        .collect();
    Ok(parse_pending_rename_multi_sz(&words))
}

/// Read-only inspection of Windows Session Manager `PendingFileRenameOperations` and
/// `PendingFileRenameOperations2`. Never writes, clears, or modifies the system queue.
fn read_system_pending_file_renames() -> Result<Vec<PendingRenameEntry>> {
    let subkey = wide(SESSION_MANAGER_SUBKEY);
    let mut hkey: HKEY = ptr::null_mut();
    let status = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(Vec::new());
    }
    if status != ERROR_SUCCESS {
        bail!("RegOpenKeyExW({SESSION_MANAGER_SUBKEY}) failed with Win32 error {status}");
    }
    let _guard = RegKeyGuard(hkey);

    let mut all = Vec::new();
    for value_name in PENDING_RENAME_VALUES {
        all.extend(read_pending_rename_value(hkey, value_name)?);
    }
    Ok(all)
}

fn find_pending_renames_for_install_dir(entries: &[PendingRenameEntry], install_dir: &Path) -> Vec<String> {
    let mut matches = Vec::new();
    for entry in entries {
        let src_hit = is_raw_path_inside_dir(&entry.source, install_dir);
        let dst_hit = entry
            .destination
            .as_deref()
            .is_some_and(|dst| is_raw_path_inside_dir(dst, install_dir));
        if src_hit || dst_hit {
            let desc = match &entry.destination {
                Some(dst) => format!("{} -> {dst}", entry.source),
                None => format!("DELETE {}", entry.source),
            };
            matches.push(desc);
        }
    }
    matches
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

const fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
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

/// Shared non-`$INSTDIR` lock path so maintenance pause never creates folders inside an emptied
/// `$INSTDIR` during pre-cleanup or uninstallation.
fn shared_maintenance_lock_path(install_dir: &Path) -> PathBuf {
    let hash = dir_hash_prefix(install_dir);
    let base = std::env::var_os("ProgramData").map_or_else(std::env::temp_dir, |pd| {
        PathBuf::from(pd).join("io.github.clash-verge-rev.clash-verge-rev")
    });
    base.join(format!("maint-lock-{hash}.json"))
}

/// Legacy lock path inside `$INSTDIR\resources\proxybridge\.maintenance-lock` for older running
/// binaries that only check the in-directory lock file.
fn legacy_maintenance_lock_path(install_dir: &Path) -> PathBuf {
    install_dir
        .join("resources")
        .join("proxybridge")
        .join(LEGACY_MAINT_LOCK_FILENAME)
}

fn legacy_pending_reboot_path(install_dir: &Path) -> PathBuf {
    install_dir
        .join("resources")
        .join("proxybridge")
        .join(LEGACY_PENDING_REBOOT_FILENAME)
}

fn write_maintenance_lock(install_dir: &Path, owner_pid: u32) {
    let creation_time = query_process_creation_time(owner_pid).unwrap_or(0);
    let lock = MaintenanceLock {
        owner_pid,
        creation_time,
    };
    let Ok(bytes) = serde_json::to_vec(&lock) else {
        return;
    };

    let shared_path = shared_maintenance_lock_path(install_dir);
    if let Some(parent) = shared_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&shared_path, &bytes);

    // Only write the legacy lock file if `$INSTDIR\resources\proxybridge` already exists so we
    // never pollute an emptied install directory.
    let legacy_path = legacy_maintenance_lock_path(install_dir);
    if legacy_path.parent().is_some_and(Path::is_dir) {
        let _ = fs::write(&legacy_path, &bytes);
    }
}

fn clear_maintenance_lock(install_dir: &Path) {
    let _ = fs::remove_file(shared_maintenance_lock_path(install_dir));
    let _ = fs::remove_file(legacy_maintenance_lock_path(install_dir));
}

fn is_lock_file_active(lock_path: &Path) -> bool {
    let Ok(bytes) = fs::read(lock_path) else {
        return false;
    };
    let Ok(lock) = serde_json::from_slice::<MaintenanceLock>(&bytes) else {
        return false;
    };
    is_process_instance_alive(lock.owner_pid, lock.creation_time)
}

fn is_install_dir_maintenance_paused(install_dir: &Path) -> bool {
    for name in maintenance_event_names(install_dir) {
        if is_named_event_signaled(&name) {
            return true;
        }
    }
    is_lock_file_active(&shared_maintenance_lock_path(install_dir))
        || is_lock_file_active(&legacy_maintenance_lock_path(install_dir))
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

/// Read-only check for pre-existing Windows reboot queue entries targeting `install_dir` and
/// legacy `.pending-reboot.json` markers left by older installers.
fn check_pending_reboot_guard_with_entries(install_dir: &Path, pending_renames: &[PendingRenameEntry]) -> Result<()> {
    let conflicts = find_pending_renames_for_install_dir(pending_renames, install_dir);
    if !conflicts.is_empty() {
        bail!(
            "Windows PendingFileRenameOperations already has pending reboot operation(s) targeting '{}' ({}). Please reboot Windows first and retry.",
            install_dir.display(),
            conflicts.join("; ")
        );
    }

    let sentinel = legacy_pending_reboot_path(install_dir);
    let bytes = match fs::read(&sentinel) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("Reading legacy pending-reboot guard {}", sentinel.display()));
        }
    };
    let manifest: LegacyPendingRebootManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("Parsing legacy pending-reboot guard {}", sentinel.display()))?;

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
            let pending = legacy_pending_file_path(&install_dir.join(rel_path));
            let _ = fs::remove_file(pending);
        }
        return Ok(());
    }
    bail!(
        "Windows reboot is required to finish a previous ProxyBridge/WinDivert update ({}) before continuing ({})",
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
    let pending_renames = read_system_pending_file_renames()?;
    check_pending_reboot_guard_with_entries(&dir, &pending_renames)
}

fn legacy_pending_file_path(target: &Path) -> PathBuf {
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
    Some(PathBuf::from(OsString::from_wide(&buffer)))
}

fn find_processes_in_dir(install_dir: &Path, exclude_pids: &[u32]) -> Result<Vec<(u32, PathBuf)>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        let err = io::Error::last_os_error();
        bail!(
            "CreateToolhelp32Snapshot failed while checking running processes under '{}': {err} (os_error={:?})",
            install_dir.display(),
            err.raw_os_error()
        );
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
    Ok(found)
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

fn cleanup_install_processes_live(install_dir: &Path, owner_pid: Option<u32>, logger: &mut MaintLogger) -> Result<()> {
    let mut exclude = vec![std::process::id()];
    if let Some(pid) = owner_pid
        && pid != 0
    {
        exclude.push(pid);
    }

    let initial = find_processes_in_dir(install_dir, &exclude)?;
    if initial.is_empty() {
        logger.log("No running processes found under install directory.");
        return Ok(());
    }

    let pids: Vec<u32> = initial.iter().map(|(pid, _)| *pid).collect();
    for (pid, image) in &initial {
        logger.log(&format!(
            "Detected running install-directory process PID={pid}: {}",
            image.display()
        ));
    }
    request_graceful_window_close(&pids);

    let deadline = Instant::now() + GRACEFUL_PROCESS_WAIT;
    while Instant::now() < deadline {
        let alive = find_processes_in_dir(install_dir, &exclude)?;
        if alive.is_empty() {
            logger.log("All install-directory processes exited gracefully.");
            return Ok(());
        }
        std::thread::sleep(PROCESS_POLL_INTERVAL);
    }

    let mut last_errors: BTreeMap<u32, Option<i32>> = BTreeMap::new();
    for round in 1..=KILL_RETRY_ROUNDS {
        let remaining = find_processes_in_dir(install_dir, &exclude)?;
        if remaining.is_empty() {
            logger.log("All install-directory processes exited after termination retry.");
            return Ok(());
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
                    last_errors.insert(*pid, err.raw_os_error());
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
                last_errors.insert(*pid, err.raw_os_error());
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

    let stubborn = find_processes_in_dir(install_dir, &exclude)?;
    if !stubborn.is_empty() {
        let summary: Vec<String> = stubborn
            .iter()
            .map(|(pid, p)| {
                format!(
                    "PID={pid} ({}, os_error={:?})",
                    p.display(),
                    last_errors.get(pid).copied().flatten()
                )
            })
            .collect();
        bail!(
            "Processes under '{}' did not exit: {}",
            install_dir.display(),
            summary.join(", ")
        );
    }
    Ok(())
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
    Ok(OsString::from_wide(slice).to_string_lossy().into_owned())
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

fn wait_service_stopped(
    svc_raw: SC_HANDLE,
    service_name: &str,
    retries: usize,
    total_wait: Duration,
    logger: &mut MaintLogger,
) -> std::result::Result<(), (u32, Option<i32>)> {
    let mut last_state = 0u32;
    let mut last_err_code = None;

    for attempt in 1..=retries {
        match query_service_state(svc_raw) {
            Ok(SERVICE_STOPPED) => return Ok(()),
            Ok(st) => last_state = st,
            Err(err) => {
                logger.log(&format!("QueryServiceStatusEx({service_name}) failed: {err:#}"));
            }
        }

        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { ControlService(svc_raw, SERVICE_CONTROL_STOP, &mut status) } == 0 {
            let err = io::Error::last_os_error();
            last_err_code = err.raw_os_error();
            if err.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE as i32) {
                if query_service_state(svc_raw).is_ok_and(|st| st == SERVICE_STOPPED) {
                    return Ok(());
                }
            } else {
                logger.log(&format!(
                    "ControlService({service_name}, STOP) attempt {attempt}/{retries} returned: {err} (os_error={last_err_code:?})"
                ));
            }
        }

        let slice_wait = total_wait / retries.max(1) as u32;
        let wait_deadline = Instant::now() + slice_wait;
        while Instant::now() < wait_deadline {
            if let Ok(st) = query_service_state(svc_raw) {
                last_state = st;
                if st == SERVICE_STOPPED {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    if let Ok(st) = query_service_state(svc_raw) {
        last_state = st;
        if st == SERVICE_STOPPED {
            return Ok(());
        }
    }
    Err((last_state, last_err_code))
}

fn stop_owned_service_live<F>(
    service_name: &str,
    delete_service: bool,
    retries: usize,
    total_wait: Duration,
    classify: F,
    logger: &mut MaintLogger,
) -> ServiceCleanupResult
where
    F: FnOnce(&str) -> ServiceOwnership,
{
    let scm_raw = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
    if scm_raw.is_null() {
        let err = io::Error::last_os_error();
        logger.log(&format!(
            "OpenSCManagerW({service_name}) failed: {err} (os_error={:?})",
            err.raw_os_error()
        ));
        return ServiceCleanupResult::Failed {
            service: service_name.to_owned(),
            binary_path: None,
            state: 0,
            error_code: err.raw_os_error(),
            detail: format!("OpenSCManagerW failed: {err}"),
        };
    }
    let _scm = ScHandleGuard(scm_raw);
    let svc_name_wide = wide(service_name);

    // Always inspect ownership read-only before requesting STOP or DELETE rights.
    let query_raw = unsafe {
        OpenServiceW(
            scm_raw,
            svc_name_wide.as_ptr(),
            SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS,
        )
    };
    if query_raw.is_null() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            logger.log(&format!("Service '{service_name}' is not registered."));
            return ServiceCleanupResult::NotInstalled;
        }
        logger.log(&format!(
            "OpenServiceW({service_name}, QUERY) failed: {err} (os_error={:?})",
            err.raw_os_error()
        ));
        return ServiceCleanupResult::Failed {
            service: service_name.to_owned(),
            binary_path: None,
            state: 0,
            error_code: err.raw_os_error(),
            detail: format!("OpenServiceW({service_name}, QUERY) failed: {err}"),
        };
    }
    let query_svc = ScHandleGuard(query_raw);

    let binary_path = match query_service_binary_path(query_raw) {
        Ok(p) => p,
        Err(err) => {
            let os_code = err.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error);
            logger.log(&format!("Failed to query '{service_name}' binary path: {err:#}"));
            return ServiceCleanupResult::Failed {
                service: service_name.to_owned(),
                binary_path: None,
                state: 0,
                error_code: os_code,
                detail: format!("QueryServiceConfigW({service_name}) failed: {err:#}"),
            };
        }
    };

    if classify(&binary_path) == ServiceOwnership::ForeignOwner {
        logger.log(&format!(
            "Service '{service_name}' belongs to another installation/application ('{binary_path}'); skipping stop/delete."
        ));
        return ServiceCleanupResult::ForeignOwner {
            service: service_name.to_owned(),
            binary_path,
        };
    }

    logger.log(&format!(
        "Service '{service_name}' is owned by this installation ('{binary_path}'); stopping..."
    ));
    drop(query_svc);

    let mut control_access = SERVICE_QUERY_STATUS | SERVICE_STOP;
    if delete_service {
        control_access |= DELETE_ACCESS;
    }
    let svc_raw = unsafe { OpenServiceW(scm_raw, svc_name_wide.as_ptr(), control_access) };
    if svc_raw.is_null() {
        let err = io::Error::last_os_error();
        logger.log(&format!(
            "OpenServiceW({service_name}, STOP) failed: {err} (os_error={:?})",
            err.raw_os_error()
        ));
        return ServiceCleanupResult::Failed {
            service: service_name.to_owned(),
            binary_path: Some(binary_path),
            state: 0,
            error_code: err.raw_os_error(),
            detail: format!("OpenServiceW({service_name}, control) failed: {err}"),
        };
    }
    let _svc = ScHandleGuard(svc_raw);

    if let Err((last_state, last_err_code)) = wait_service_stopped(svc_raw, service_name, retries, total_wait, logger) {
        logger.log(&format!(
            "Service '{service_name}' did not reach SERVICE_STOPPED (state={last_state}, os_error={last_err_code:?})."
        ));
        return ServiceCleanupResult::Failed {
            service: service_name.to_owned(),
            detail: format!(
                "Service '{service_name}' (binary='{binary_path}') stayed in state {last_state} (os_error={last_err_code:?})"
            ),
            binary_path: Some(binary_path),
            state: last_state,
            error_code: last_err_code,
        };
    }

    if delete_service {
        if unsafe { DeleteService(svc_raw) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_SERVICE_MARKED_FOR_DELETE as i32) {
                logger.log(&format!(
                    "DeleteService({service_name}) failed: {err} (os_error={:?})",
                    err.raw_os_error()
                ));
                return ServiceCleanupResult::Failed {
                    service: service_name.to_owned(),
                    binary_path: Some(binary_path),
                    state: SERVICE_STOPPED,
                    error_code: err.raw_os_error(),
                    detail: format!("DeleteService({service_name}) failed: {err}"),
                };
            }
        }
        logger.log(&format!("Service '{service_name}' stopped and deleted cleanly."));
        ServiceCleanupResult::StoppedAndDeleted
    } else {
        logger.log(&format!("Service '{service_name}' reached SERVICE_STOPPED."));
        ServiceCleanupResult::Stopped
    }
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

fn probe_directory_writable(dir: &Path) -> io::Result<()> {
    let mut existing = dir.to_path_buf();
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent.to_path_buf(),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no existing ancestor directory",
                ));
            }
        }
    }
    let probe = existing.join(format!(".clash-verge-perm-probe-{}.tmp", std::process::id()));
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&probe)?;
    drop(file);
    let _ = fs::remove_file(&probe);
    Ok(())
}

trait MaintenanceOps {
    fn read_pending_file_renames(&mut self) -> Result<Vec<PendingRenameEntry>>;
    fn stop_install_processes(
        &mut self,
        install_dir: &Path,
        owner_pid: Option<u32>,
        logger: &mut MaintLogger,
    ) -> Result<()>;
    fn stop_owned_verge_service(&mut self, install_dir: &Path, logger: &mut MaintLogger) -> ServiceCleanupResult;
    fn stop_owned_windivert(
        &mut self,
        install_dir: &Path,
        delete_service: bool,
        logger: &mut MaintLogger,
    ) -> ServiceCleanupResult;
    fn probe_dir_writable(&mut self, dir: &Path) -> io::Result<()>;
    fn probe_writable(&mut self, path: &Path) -> io::Result<()>;
    fn copy_file(&mut self, from: &Path, to: &Path) -> io::Result<u64>;
    fn rename_file(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&mut self, path: &Path) -> io::Result<()>;
    fn hash_file(&mut self, path: &Path) -> Result<String>;
    fn sleep(&mut self, duration: Duration);
}

struct LiveMaintenanceOps;

impl MaintenanceOps for LiveMaintenanceOps {
    fn read_pending_file_renames(&mut self) -> Result<Vec<PendingRenameEntry>> {
        read_system_pending_file_renames()
    }

    fn stop_install_processes(
        &mut self,
        install_dir: &Path,
        owner_pid: Option<u32>,
        logger: &mut MaintLogger,
    ) -> Result<()> {
        cleanup_install_processes_live(install_dir, owner_pid, logger)
    }

    fn stop_owned_verge_service(&mut self, install_dir: &Path, logger: &mut MaintLogger) -> ServiceCleanupResult {
        let managed = managed_verge_service_binary_path();
        stop_owned_service_live(
            VERGE_SERVICE_NAME,
            false,
            SERVICE_STOP_RETRIES,
            SERVICE_STOP_WAIT,
            |bin| classify_verge_service_ownership(bin, install_dir, managed.as_deref()),
            logger,
        )
    }

    fn stop_owned_windivert(
        &mut self,
        install_dir: &Path,
        delete_service: bool,
        logger: &mut MaintLogger,
    ) -> ServiceCleanupResult {
        let res = stop_owned_service_live(
            WINDIVERT_SERVICE_NAME,
            delete_service,
            DRIVER_STOP_RETRIES,
            DRIVER_STOP_WAIT,
            |bin| classify_windivert_ownership(bin, install_dir),
            logger,
        );
        if matches!(
            res,
            ServiceCleanupResult::Stopped | ServiceCleanupResult::StoppedAndDeleted
        ) {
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
        }
        res
    }

    fn probe_dir_writable(&mut self, dir: &Path) -> io::Result<()> {
        probe_directory_writable(dir)
    }

    fn probe_writable(&mut self, path: &Path) -> io::Result<()> {
        probe_file_writable_exclusively(path)
    }

    fn copy_file(&mut self, from: &Path, to: &Path) -> io::Result<u64> {
        fs::copy(from, to)
    }

    fn rename_file(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn hash_file(&mut self, path: &Path) -> Result<String> {
        sha256_file(path)
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

fn ensure_service_cleanup_ok(result: ServiceCleanupResult) -> Result<()> {
    match result {
        ServiceCleanupResult::NotInstalled
        | ServiceCleanupResult::ForeignOwner { .. }
        | ServiceCleanupResult::Stopped
        | ServiceCleanupResult::StoppedAndDeleted => Ok(()),
        ServiceCleanupResult::Failed {
            service,
            binary_path,
            state,
            error_code,
            detail,
        } => bail!(
            "Failed to stop service '{service}' (binary={binary_path:?}, state={state}, os_error={error_code:?}): {detail}"
        ),
    }
}

/// Unified cleanup sequence shared by pre-install, pre-overwrite, and uninstall:
/// 1. Read-only check of Windows `PendingFileRenameOperations` for `install_dir`.
/// 2. Stop and verify exit of all processes running from `install_dir`.
/// 3. Stop and confirm `SERVICE_STOPPED` for ownership-verified `clash_verge_service`.
/// 4. Stop and confirm `SERVICE_STOPPED` for ownership-verified `WinDivert` (and delete if requested).
fn run_unified_cleanup_with_ops<O: MaintenanceOps>(
    install_dir: &Path,
    owner_pid: Option<u32>,
    delete_windivert: bool,
    ops: &mut O,
    logger: &mut MaintLogger,
) -> Result<()> {
    let pending_renames = ops.read_pending_file_renames()?;
    let conflicts = find_pending_renames_for_install_dir(&pending_renames, install_dir);
    if !conflicts.is_empty() {
        bail!(
            "Windows PendingFileRenameOperations already has pending reboot operation(s) targeting '{}' ({}). Please reboot Windows first and retry.",
            install_dir.display(),
            conflicts.join("; ")
        );
    }

    ops.stop_install_processes(install_dir, owner_pid, logger)?;

    let verge_res = ops.stop_owned_verge_service(install_dir, logger);
    logger.log(&format!("clash_verge_service cleanup result: {verge_res:?}"));
    ensure_service_cleanup_ok(verge_res)?;

    let driver_res = ops.stop_owned_windivert(install_dir, delete_windivert, logger);
    logger.log(&format!("WinDivert cleanup result: {driver_res:?}"));
    ensure_service_cleanup_ok(driver_res)?;

    Ok(())
}

#[derive(Clone, Debug)]
struct PlannedFile {
    rel_path: String,
    source: PathBuf,
    target: PathBuf,
    staged_sha: String,
    needs_replace: bool,
}

fn collect_planned_files<O: MaintenanceOps>(
    install_dir: &Path,
    stage_dir: &Path,
    main_exe: Option<&Path>,
    ops: &mut O,
) -> Result<Vec<PlannedFile>> {
    let mut items = Vec::new();
    if let Some(exe_src) = main_exe {
        let staged_sha = ops.hash_file(exe_src)?;
        let target = install_dir.join("clash-verge.exe");
        let needs_replace = ops
            .hash_file(&target)
            .map_or(true, |cur| !cur.eq_ignore_ascii_case(&staged_sha));
        items.push(PlannedFile {
            rel_path: "clash-verge.exe".into(),
            source: exe_src.to_path_buf(),
            target,
            staged_sha,
            needs_replace,
        });
    }

    if !stage_dir.is_dir() {
        bail!("ProxyBridge stage directory does not exist: {}", stage_dir.display());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(stage_dir)
        .with_context(|| format!("Reading stage dir {}", stage_dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_file())
        .collect();
    entries.sort();
    if entries.is_empty() {
        bail!("ProxyBridge stage directory is empty: {}", stage_dir.display());
    }
    for src in entries {
        let Some(file_name) = src.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let staged_sha = ops.hash_file(&src)?;
        let rel_path = format!(r"resources\proxybridge\{file_name}");
        let target = install_dir.join(&rel_path);
        let needs_replace = ops
            .hash_file(&target)
            .map_or(true, |cur| !cur.eq_ignore_ascii_case(&staged_sha));
        items.push(PlannedFile {
            rel_path,
            source: src,
            target,
            staged_sha,
            needs_replace,
        });
    }

    Ok(items)
}

fn preflight_check_files<O: MaintenanceOps>(
    files: &[(String, PathBuf)],
    check_parent_dirs: bool,
    ops: &mut O,
    logger: &mut MaintLogger,
) -> Result<()> {
    if check_parent_dirs {
        let mut checked_dirs = BTreeSet::new();
        for (_, path) in files {
            if let Some(parent) = path.parent()
                && checked_dirs.insert(parent.to_path_buf())
            {
                ops.probe_dir_writable(parent).map_err(|err| {
                    anyhow::anyhow!(
                        "Directory '{}' is not writable: {err} (os_error={:?})",
                        parent.display(),
                        err.raw_os_error()
                    )
                })?;
            }
        }
    }

    let mut locked: Vec<(String, PathBuf, io::Error)> = Vec::new();
    for attempt in 1..=FILE_PROBE_RETRIES {
        locked.clear();
        for (label, path) in files {
            if let Err(err) = ops.probe_writable(path) {
                locked.push((label.clone(), path.clone(), err));
            }
        }
        if locked.is_empty() {
            return Ok(());
        }
        logger.log(&format!(
            "Preflight lock/permission check attempt {attempt}/{FILE_PROBE_RETRIES} found {} blocked file(s): {}",
            locked.len(),
            locked
                .iter()
                .map(|(label, path, e)| format!("{label} ('{}': {e}, os_error={:?})", path.display(), e.raw_os_error()))
                .collect::<Vec<_>>()
                .join("; ")
        ));
        if attempt < FILE_PROBE_RETRIES {
            ops.sleep(FILE_PROBE_DELAY);
        }
    }

    let detail = locked
        .iter()
        .map(|(label, path, e)| format!("{label} ('{}': {e}, os_error={:?})", path.display(), e.raw_os_error()))
        .collect::<Vec<_>>()
        .join("; ");
    bail!("Target file(s) are locked or not writable before modification: {detail}")
}

fn rollback_swapped_files<O: MaintenanceOps>(
    swapped: Vec<(PathBuf, Option<PathBuf>)>,
    staged_new: &[PathBuf],
    ops: &mut O,
    logger: &mut MaintLogger,
) -> Vec<String> {
    let mut rollback_errors = Vec::new();
    for (target, bak_opt) in swapped.into_iter().rev() {
        if let Err(err) = ops.remove_file(&target)
            && err.kind() != io::ErrorKind::NotFound
        {
            let msg = format!(
                "remove replaced '{}' failed: {err} (os_error={:?})",
                target.display(),
                err.raw_os_error()
            );
            logger.log(&format!("ROLLBACK ERROR: {msg}"));
            rollback_errors.push(msg);
            continue;
        }
        if let Some(bak) = bak_opt
            && let Err(err) = ops.rename_file(&bak, &target)
        {
            let msg = format!(
                "restore backup '{}' -> '{}' failed: {err} (os_error={:?})",
                bak.display(),
                target.display(),
                err.raw_os_error()
            );
            logger.log(&format!("ROLLBACK ERROR: {msg}"));
            rollback_errors.push(msg);
        }
    }
    for path in staged_new {
        let _ = ops.remove_file(path);
    }
    rollback_errors
}

fn sync_files_with_ops<O: MaintenanceOps>(
    install_dir: &Path,
    stage_dir: &Path,
    main_exe: Option<&Path>,
    owner_pid: Option<u32>,
    ops: &mut O,
    logger: &mut MaintLogger,
) -> Result<SyncOutcome> {
    // Check pre-existing Windows reboot queue BEFORE SHA-256 skip or missing-target shortcuts.
    let pending_renames = ops.read_pending_file_renames()?;
    let conflicts = find_pending_renames_for_install_dir(&pending_renames, install_dir);
    if !conflicts.is_empty() {
        bail!(
            "Windows PendingFileRenameOperations already has pending reboot operation(s) targeting '{}' ({}). Please reboot Windows first and retry.",
            install_dir.display(),
            conflicts.join("; ")
        );
    }

    let planned = collect_planned_files(install_dir, stage_dir, main_exe, ops)?;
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

    let windivert_changed = to_replace.iter().any(|item| {
        item.target
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(is_windivert_component)
    });

    // Re-verify right before overwriting: processes exited, clash_verge_service stopped, and
    // ownership-verified WinDivert stopped (plus deleted when WinDivert files are changing).
    run_unified_cleanup_with_ops(install_dir, owner_pid, windivert_changed, ops, logger)?;

    if to_replace.is_empty() {
        let _ = fs::remove_file(legacy_pending_reboot_path(install_dir));
        return Ok(SyncOutcome::Completed {
            replaced: Vec::new(),
            skipped,
        });
    }

    // Preflight: verify every target directory and changed target file is writable/deletable
    // BEFORE modifying ANY target file. Never schedule reboot replacements on lock failure.
    let preflight_targets: Vec<(String, PathBuf)> = to_replace
        .iter()
        .map(|item| (item.rel_path.clone(), item.target.clone()))
        .collect();
    preflight_check_files(&preflight_targets, true, ops, logger)?;

    // Phase 1: Stage `.new` copies and verify staged SHA-256 before touching any live target.
    let mut staged_new: Vec<PathBuf> = Vec::with_capacity(to_replace.len());
    for item in &to_replace {
        if let Some(parent) = item.target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("Creating directory {}", parent.display()))?;
        }
        let new_path = temp_new_file_path(&item.target);
        if let Err(err) = ops.copy_file(&item.source, &new_path) {
            let os_err = err.raw_os_error();
            for p in &staged_new {
                let _ = ops.remove_file(p);
            }
            return Err(err).with_context(|| {
                format!(
                    "Staging {} -> {} (os_error={os_err:?})",
                    item.source.display(),
                    new_path.display(),
                )
            });
        }
        let staged_copy_sha = match ops.hash_file(&new_path) {
            Ok(sha) => sha,
            Err(err) => {
                let _ = ops.remove_file(&new_path);
                for p in &staged_new {
                    let _ = ops.remove_file(p);
                }
                return Err(err);
            }
        };
        if !staged_copy_sha.eq_ignore_ascii_case(&item.staged_sha) {
            let _ = ops.remove_file(&new_path);
            for p in &staged_new {
                let _ = ops.remove_file(p);
            }
            bail!(
                "SHA-256 verification failed on staged file {}: expected {}, got {}",
                new_path.display(),
                item.staged_sha,
                staged_copy_sha
            );
        }
        staged_new.push(new_path);
    }

    // Phase 2: Transactional swap while keeping `.bak` backups until final verification passes.
    let mut swapped: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(to_replace.len());
    let mut tx_error: Option<anyhow::Error> = None;

    for (item, new_path) in to_replace.iter().zip(&staged_new) {
        let bak_path = if item.target.exists() {
            let bak = backup_file_path(&item.target);
            let _ = ops.remove_file(&bak);
            if let Err(err) = ops.rename_file(&item.target, &bak) {
                tx_error = Some(anyhow::anyhow!(
                    "Backing up '{}' -> '{}' failed: {err} (os_error={:?})",
                    item.target.display(),
                    bak.display(),
                    err.raw_os_error()
                ));
                break;
            }
            Some(bak)
        } else {
            None
        };

        if let Err(err) = ops.rename_file(new_path, &item.target) {
            let mut primary = anyhow::anyhow!(
                "Replacing '{}' from '{}' failed: {err} (os_error={:?})",
                item.target.display(),
                new_path.display(),
                err.raw_os_error()
            );
            if let Some(bak) = &bak_path
                && let Err(rb_err) = ops.rename_file(bak, &item.target)
            {
                primary = anyhow::anyhow!(
                    "{primary}; immediate backup restore '{}' -> '{}' also failed: {rb_err} (os_error={:?})",
                    bak.display(),
                    item.target.display(),
                    rb_err.raw_os_error()
                );
            }
            tx_error = Some(primary);
            break;
        }
        swapped.push((item.target.clone(), bak_path));
    }

    // Phase 3: Verify SHA-256 of ALL replaced files BEFORE deleting any `.bak` backups!
    let mut replaced = Vec::with_capacity(to_replace.len());
    if tx_error.is_none() {
        for item in &to_replace {
            match ops.hash_file(&item.target) {
                Ok(final_sha) if final_sha.eq_ignore_ascii_case(&item.staged_sha) => {
                    replaced.push(item.rel_path.clone());
                }
                Ok(final_sha) => {
                    tx_error = Some(anyhow::anyhow!(
                        "SHA-256 verification failed after replacing '{}': expected {}, got {}",
                        item.target.display(),
                        item.staged_sha,
                        final_sha
                    ));
                    break;
                }
                Err(err) => {
                    tx_error = Some(err.context(format!(
                        "Reading '{}' for post-replacement SHA-256 verification",
                        item.target.display()
                    )));
                    break;
                }
            }
        }
    }

    if let Some(err) = tx_error {
        logger.log(&format!(
            "Replacement/verification failed ({err:#}); rolling back {} file(s)...",
            swapped.len()
        ));
        let rollback_errors = rollback_swapped_files(swapped, &staged_new, ops, logger);
        if !rollback_errors.is_empty() {
            bail!("{err:#}; ROLLBACK ALSO FAILED: {}", rollback_errors.join("; "));
        }
        return Err(err);
    }

    // Phase 4: All new files verified — now safely remove `.bak` backups and legacy leftovers.
    for (_, bak_opt) in swapped {
        if let Some(bak) = bak_opt {
            let _ = ops.remove_file(&bak);
        }
    }
    let _ = ops.remove_file(&legacy_pending_reboot_path(install_dir));
    for item in &to_replace {
        let _ = ops.remove_file(&legacy_pending_file_path(&item.target));
    }

    Ok(SyncOutcome::Completed { replaced, skipped })
}

fn collect_uninstall_removal_targets(install_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut preflight = Vec::new();
    let main_exe = install_dir.join("clash-verge.exe");
    if main_exe.exists() {
        preflight.push(("clash-verge.exe".into(), main_exe));
    }
    let service_exe = install_dir.join("resources").join("clash-verge-service.exe");
    if service_exe.exists() {
        preflight.push((r"resources\clash-verge-service.exe".into(), service_exe));
    }

    let pb_dir = install_dir.join("resources").join("proxybridge");
    for name in PROXYBRIDGE_RUNTIME_FILES {
        let path = pb_dir.join(name);
        if path.exists() {
            preflight.push((format!(r"resources\proxybridge\{name}"), path));
        }
    }
    preflight
}

fn remove_file_with_retries<O: MaintenanceOps>(path: &Path, ops: &mut O) -> io::Result<()> {
    let mut last_err = None;
    for attempt in 1..=FILE_PROBE_RETRIES {
        match ops.remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < FILE_PROBE_RETRIES {
                    ops.sleep(FILE_PROBE_DELAY);
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("unknown file removal error")))
}

fn cleanup_uninstall_with_ops<O: MaintenanceOps>(
    install_dir: &Path,
    owner_pid: Option<u32>,
    keep_proxybridge: bool,
    ops: &mut O,
    logger: &mut MaintLogger,
) -> Result<UninstallOutcome> {
    // Always run full unified cleanup first (reboot-queue check, processes, clash_verge_service,
    // owned WinDivert), even if $INSTDIR or resources\proxybridge is already empty.
    run_unified_cleanup_with_ops(install_dir, owner_pid, !keep_proxybridge, ops, logger)?;

    if keep_proxybridge {
        logger.log("Preserving resources\\proxybridge files for in-place upgrade.");
        return Ok(UninstallOutcome::Completed { removed: Vec::new() });
    }

    // Preflight-check ALL files that full uninstall will delete BEFORE deleting any file,
    // uninstaller binary, or registry entry.
    let preflight_targets = collect_uninstall_removal_targets(install_dir);
    if !preflight_targets.is_empty() {
        preflight_check_files(&preflight_targets, false, ops, logger)?;
    }

    let pb_dir = install_dir.join("resources").join("proxybridge");
    let _ = ops.remove_file(&legacy_pending_reboot_path(install_dir));
    let _ = ops.remove_file(&legacy_maintenance_lock_path(install_dir));

    if !pb_dir.exists() {
        return Ok(UninstallOutcome::Completed { removed: Vec::new() });
    }

    if let Ok(entries) = fs::read_dir(&pb_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(ext) = path.extension().and_then(OsStr::to_str)
                && (ext.eq_ignore_ascii_case("pending")
                    || ext.eq_ignore_ascii_case("bak")
                    || ext.eq_ignore_ascii_case("new"))
            {
                let _ = ops.remove_file(&path);
            }
        }
    }

    let mut removed = Vec::new();
    for name in PROXYBRIDGE_RUNTIME_FILES {
        let path = pb_dir.join(name);
        if !path.exists() {
            continue;
        }
        remove_file_with_retries(&path, ops).map_err(|err| {
            anyhow::anyhow!(
                "Failed to delete '{}' synchronously: {err} (os_error={:?})",
                path.display(),
                err.raw_os_error()
            )
        })?;
        removed.push((*name).to_owned());
        logger.log(&format!("Removed {}", path.display()));
    }

    let _ = fs::remove_dir(&pb_dir);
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
            match run_unified_cleanup_with_ops(&install_dir, owner_pid, false, &mut ops, &mut logger) {
                Ok(()) => {
                    logger.log("prepare-cleanup succeeded.");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    clear_maintenance_lock(&install_dir);
                    logger.log(&format!("prepare-cleanup FAILED: {err:#}"));
                    ExitCode::from(1)
                }
            }
        }
        "sync-files" => {
            let owner_pid = parse_arg_value(&args, "--owner-pid").and_then(|v| v.parse::<u32>().ok());
            let stage_dir = parse_arg_value(&args, "--stage-dir")
                .map_or_else(|| PathBuf::from("__missing_stage_dir__"), PathBuf::from);
            let main_exe = parse_arg_value(&args, "--main-exe").map(PathBuf::from);
            let _event_guard = MaintenanceEventGuard::acquire(&install_dir);
            let mut ops = LiveMaintenanceOps;
            match sync_files_with_ops(
                &install_dir,
                &stage_dir,
                main_exe.as_deref(),
                owner_pid,
                &mut ops,
                &mut logger,
            ) {
                Ok(SyncOutcome::Completed { replaced, skipped }) => {
                    logger.log(&format!(
                        "sync-files succeeded: replaced={replaced:?}, skipped={skipped:?}"
                    ));
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    clear_maintenance_lock(&install_dir);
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
            match cleanup_uninstall_with_ops(&install_dir, owner_pid, keep_proxybridge, &mut ops, &mut logger) {
                Ok(UninstallOutcome::Completed { removed }) => {
                    if !keep_proxybridge {
                        clear_maintenance_lock(&install_dir);
                    }
                    logger.log(&format!("cleanup-uninstall succeeded: removed={removed:?}"));
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    clear_maintenance_lock(&install_dir);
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
        pending_renames: Vec<PendingRenameEntry>,
        process_stop_error: Option<String>,
        verge_service_result: Option<ServiceCleanupResult>,
        driver_result: Option<ServiceCleanupResult>,
        driver_stop_calls: Vec<bool>,
        verge_service_stop_calls: usize,
        locked_files: BTreeSet<String>,
        unlock_after_probes: usize,
        probe_counts: BTreeMap<String, usize>,
        fail_rename_to_target: Option<String>,
        fail_rollback_target: Option<String>,
        corrupt_hash_target: Option<String>,
        corrupt_hash_remaining: usize,
    }

    impl MaintenanceOps for MockOps {
        fn read_pending_file_renames(&mut self) -> Result<Vec<PendingRenameEntry>> {
            Ok(self.pending_renames.clone())
        }

        fn stop_install_processes(
            &mut self,
            _install_dir: &Path,
            _owner_pid: Option<u32>,
            _logger: &mut MaintLogger,
        ) -> Result<()> {
            if let Some(msg) = &self.process_stop_error {
                bail!("{msg}");
            }
            Ok(())
        }

        fn stop_owned_verge_service(&mut self, _install_dir: &Path, _logger: &mut MaintLogger) -> ServiceCleanupResult {
            self.verge_service_stop_calls += 1;
            self.verge_service_result
                .clone()
                .unwrap_or(ServiceCleanupResult::NotInstalled)
        }

        fn stop_owned_windivert(
            &mut self,
            _install_dir: &Path,
            delete_service: bool,
            _logger: &mut MaintLogger,
        ) -> ServiceCleanupResult {
            self.driver_stop_calls.push(delete_service);
            self.driver_result.clone().unwrap_or(ServiceCleanupResult::NotInstalled)
        }

        fn probe_dir_writable(&mut self, dir: &Path) -> io::Result<()> {
            probe_directory_writable(dir)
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
            probe_file_writable_exclusively(path)
        }

        fn copy_file(&mut self, from: &Path, to: &Path) -> io::Result<u64> {
            fs::copy(from, to)
        }

        fn rename_file(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            let to_name = to
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let from_name = from
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if from_name.ends_with(".new")
                && self
                    .fail_rename_to_target
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(&to_name))
            {
                return Err(io::Error::from_raw_os_error(5)); // ERROR_ACCESS_DENIED
            }
            if from_name.ends_with(".bak")
                && self
                    .fail_rollback_target
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(&to_name))
            {
                return Err(io::Error::from_raw_os_error(32)); // ERROR_SHARING_VIOLATION
            }
            fs::rename(from, to)
        }

        fn remove_file(&mut self, path: &Path) -> io::Result<()> {
            fs::remove_file(path)
        }

        fn hash_file(&mut self, path: &Path) -> Result<String> {
            let name = path
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if self.corrupt_hash_remaining > 0
                && self
                    .corrupt_hash_target
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(&name))
                && path.exists()
            {
                self.corrupt_hash_remaining -= 1;
                return Ok("0".repeat(64));
            }
            sha256_file(path)
        }

        fn sleep(&mut self, _duration: Duration) {}
    }

    #[test]
    fn ownership_verification_is_strict_for_windivert_and_verge_service() {
        let install_dir = Path::new(r"C:\Program Files\Clash Verge");
        assert_eq!(
            classify_windivert_ownership(
                r"\??\C:\Program Files\Clash Verge\resources\proxybridge\WinDivert64.sys",
                install_dir,
            ),
            ServiceOwnership::OwnedCurrentInstall
        );
        assert_eq!(
            classify_windivert_ownership(
                r#""c:/program files/clash verge/resources/proxybridge/windivert32.sys""#,
                install_dir,
            ),
            ServiceOwnership::OwnedCurrentInstall
        );
        // Another installation's WinDivert path MUST NEVER be touched even if missing on disk.
        assert_eq!(
            classify_windivert_ownership(
                r"\??\D:\OldClashVerge\resources\proxybridge\WinDivert64.sys",
                install_dir,
            ),
            ServiceOwnership::ForeignOwner
        );
        assert_eq!(
            classify_windivert_ownership(r"\??\C:\Tools\GoodbyeDPI\WinDivert64.sys", install_dir),
            ServiceOwnership::ForeignOwner
        );

        let managed = Path::new(r"C:\ProgramData\clash-verge-service\bin\clash-verge-service.exe");
        assert_eq!(
            classify_verge_service_ownership(
                r#""C:\ProgramData\clash-verge-service\bin\clash-verge-service.exe" --service"#,
                install_dir,
                Some(managed),
            ),
            ServiceOwnership::OwnedCurrentInstall
        );
        assert_eq!(
            classify_verge_service_ownership(
                r"C:\Program Files\Clash Verge\resources\clash-verge-service.exe",
                install_dir,
                Some(managed),
            ),
            ServiceOwnership::OwnedCurrentInstall
        );
        assert_eq!(
            classify_verge_service_ownership(
                r"D:\OtherInstall\resources\clash-verge-service.exe",
                install_dir,
                Some(managed),
            ),
            ServiceOwnership::ForeignOwner
        );
    }

    #[test]
    fn pending_rename_queue_blocks_current_install_even_when_unchanged_or_missing_and_ignores_other_dirs() -> Result<()>
    {
        let tmp = TempDirGuard::new("pending-queue");
        let install = tmp.0.join("ClashVerge");
        let other = tmp.0.join("OtherApp");
        let stage = tmp.0.join("stage");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::create_dir_all(&stage)?;
        fs::write(pb.join("WinDivert64.sys"), b"same-sys")?;
        fs::write(stage.join("WinDivert64.sys"), b"same-sys")?;

        // Parse REG_MULTI_SZ format (pair with '!' replace prefix + delete pair with empty destination).
        let raw_multi = format!(
            "\\??\\{}\\resources\\proxybridge\\WinDivert64.sys.pending\0!\\??\\{}\\resources\\proxybridge\\WinDivert64.sys\0\\??\\{}\\old.dll\0\0\0",
            install.display(),
            install.display(),
            other.display(),
        );
        let words: Vec<u16> = raw_multi.encode_utf16().collect();
        let parsed = parse_pending_rename_multi_sz(&words);
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].destination.is_some());
        assert!(parsed[1].destination.is_none());

        // Entry targeting THIS install dir MUST block sync even though SHA-256 is identical!
        let mut ops = MockOps {
            pending_renames: vec![parsed[0].clone()],
            ..MockOps::default()
        };
        let mut logger = MaintLogger::new(None);
        let err = sync_files_with_ops(&install, &stage, None, None, &mut ops, &mut logger)
            .expect_err("must refuse install when PendingFileRenameOperations targets install_dir");
        assert!(err.to_string().contains("PendingFileRenameOperations"));

        // Entry targeting THIS install dir MUST also block cleanup even if directory was emptied!
        let emptied = tmp.0.join("EmptiedInstall");
        let mut ops_emptied = MockOps {
            pending_renames: vec![PendingRenameEntry {
                source: format!(r"\??\{}\clash-verge.exe", emptied.display()),
                destination: None,
            }],
            ..MockOps::default()
        };
        let err_empty = run_unified_cleanup_with_ops(&emptied, None, false, &mut ops_emptied, &mut logger)
            .expect_err("must block even when target does not exist");
        assert!(err_empty.to_string().contains("PendingFileRenameOperations"));

        // Entry targeting ANOTHER directory MUST NOT block this installation.
        let mut ops_other = MockOps {
            pending_renames: vec![parsed[1].clone()],
            ..MockOps::default()
        };
        let outcome = sync_files_with_ops(&install, &stage, None, None, &mut ops_other, &mut logger)?;
        assert_eq!(
            outcome,
            SyncOutcome::Completed {
                replaced: Vec::new(),
                skipped: vec![r"resources\proxybridge\WinDivert64.sys".into()],
            }
        );
        Ok(())
    }

    #[test]
    fn unified_cleanup_fails_on_stop_pending_service_or_stubborn_process() {
        let tmp = TempDirGuard::new("cleanup-fail");
        let mut logger = MaintLogger::new(None);

        let mut ops_proc = MockOps {
            process_stop_error: Some("PID=4242 still running".into()),
            ..MockOps::default()
        };
        assert!(run_unified_cleanup_with_ops(&tmp.0, None, false, &mut ops_proc, &mut logger).is_err());

        let mut ops_verge = MockOps {
            verge_service_result: Some(ServiceCleanupResult::Failed {
                service: VERGE_SERVICE_NAME.into(),
                binary_path: Some(r"C:\ProgramData\clash-verge-service\bin\clash-verge-service.exe".into()),
                state: 3, // SERVICE_STOP_PENDING
                error_code: Some(1053),
                detail: "stayed in SERVICE_STOP_PENDING".into(),
            }),
            ..MockOps::default()
        };
        let err = run_unified_cleanup_with_ops(&tmp.0, None, false, &mut ops_verge, &mut logger)
            .expect_err("STOP_PENDING must fail");
        assert!(err.to_string().contains("clash_verge_service"));
        assert!(err.to_string().contains("1053"));

        let mut ops_drv = MockOps {
            driver_result: Some(ServiceCleanupResult::Failed {
                service: WINDIVERT_SERVICE_NAME.into(),
                binary_path: Some(
                    tmp.0
                        .join(r"resources\proxybridge\WinDivert64.sys")
                        .display()
                        .to_string(),
                ),
                state: 3, // SERVICE_STOP_PENDING
                error_code: Some(1051),
                detail: "handle still open".into(),
            }),
            ..MockOps::default()
        };
        let err_drv = run_unified_cleanup_with_ops(&tmp.0, None, true, &mut ops_drv, &mut logger)
            .expect_err("WinDivert STOP_PENDING must fail");
        assert!(err_drv.to_string().contains("WinDivert"));
        assert!(err_drv.to_string().contains("1051"));
    }

    #[test]
    fn sync_skips_identical_windivert_and_replaces_only_changed_core() -> Result<()> {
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

        let mut ops = MockOps::default();
        ops.locked_files.insert("windivert64.sys".into());
        let mut logger = MaintLogger::new(None);

        let outcome = sync_files_with_ops(&install, &stage, None, None, &mut ops, &mut logger)?;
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
        // WinDivert files unchanged -> driver service is checked/stopped (delete_service=false), never deleted.
        assert_eq!(ops.driver_stop_calls, vec![false]);
        assert_eq!(fs::read(pb.join("ProxyBridgeCore.dll"))?, b"proxybridge-new");
        assert_eq!(fs::read(pb.join("WinDivert64.sys"))?, b"windivert-2.2.2-sys");
        Ok(())
    }

    #[test]
    fn sync_windivert_version_upgrade_stops_and_deletes_driver_and_replaces_synchronously() -> Result<()> {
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
            driver_result: Some(ServiceCleanupResult::StoppedAndDeleted),
            unlock_after_probes: 2,
            ..MockOps::default()
        };
        ops.locked_files.insert("windivert64.sys".into());
        let mut logger = MaintLogger::new(None);

        let outcome = sync_files_with_ops(&install, &stage, None, None, &mut ops, &mut logger)?;
        assert!(matches!(outcome, SyncOutcome::Completed { .. }));
        assert_eq!(ops.driver_stop_calls, vec![true]);
        assert_eq!(fs::read(pb.join("WinDivert64.sys"))?, b"windivert-new-sys");
        assert_eq!(fs::read(pb.join("WinDivert.dll"))?, b"windivert-new-dll");
        Ok(())
    }

    #[test]
    fn sync_aborts_synchronously_without_touching_files_when_locked() -> Result<()> {
        let tmp = TempDirGuard::new("locked-abort");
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

        let mut ops = MockOps::default();
        ops.locked_files.insert("windivert64.sys".into());
        let mut logger = MaintLogger::new(None);

        let err = sync_files_with_ops(&install, &stage, None, None, &mut ops, &mut logger)
            .expect_err("locked file must abort synchronously");
        assert!(err.to_string().contains("WinDivert64.sys"));
        assert!(err.to_string().contains("32"));

        // Zero target files modified and no legacy .pending-reboot.json created.
        assert_eq!(fs::read(pb.join("WinDivert64.sys"))?, b"windivert-old-sys");
        assert_eq!(fs::read(pb.join("WinDivert.dll"))?, b"windivert-old-dll");
        assert_eq!(fs::read(pb.join("ProxyBridgeCore.dll"))?, b"core-old");
        assert!(!legacy_pending_reboot_path(&install).exists());
        Ok(())
    }

    #[test]
    fn sync_rolls_back_from_preserved_backups_on_sha256_mismatch_and_reports_rollback_failure() -> Result<()> {
        let tmp = TempDirGuard::new("rollback");
        let install = tmp.0.join("install");
        let stage = tmp.0.join("stage");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::create_dir_all(&stage)?;

        fs::write(pb.join("ProxyBridgeCore.dll"), b"core-old")?;
        fs::write(pb.join("WinDivert.dll"), b"dll-old")?;
        fs::write(stage.join("ProxyBridgeCore.dll"), b"core-new")?;
        fs::write(stage.join("WinDivert.dll"), b"dll-new")?;

        // Corrupt post-swap SHA-256 verification on WinDivert.dll (called after stage hash + target hash + .new hash).
        // Instead of guessing hash count, fail swap on the second file first to verify rollback succeeds cleanly.
        let mut ops = MockOps {
            fail_rename_to_target: Some("windivert.dll".into()),
            ..MockOps::default()
        };
        let mut logger = MaintLogger::new(None);
        let err =
            sync_files_with_ops(&install, &stage, None, None, &mut ops, &mut logger).expect_err("swap error must fail");
        assert!(err.to_string().contains("WinDivert.dll"));
        assert_eq!(fs::read(pb.join("ProxyBridgeCore.dll"))?, b"core-old");
        assert_eq!(fs::read(pb.join("WinDivert.dll"))?, b"dll-old");
        assert!(!pb.join("ProxyBridgeCore.dll.bak").exists());
        assert!(!pb.join("WinDivert.dll.new").exists());

        // Now simulate rollback failure too and confirm the error explicitly reports it!
        let mut ops_rb_fail = MockOps {
            fail_rename_to_target: Some("windivert.dll".into()),
            fail_rollback_target: Some("proxybridgecore.dll".into()),
            ..MockOps::default()
        };
        let err_rb = sync_files_with_ops(&install, &stage, None, None, &mut ops_rb_fail, &mut logger)
            .expect_err("swap + rollback failure must report rollback error");
        assert!(err_rb.to_string().contains("ROLLBACK ALSO FAILED"));
        assert!(err_rb.to_string().contains("ProxyBridgeCore.dll"));
        Ok(())
    }

    #[test]
    fn sync_keeps_backups_until_final_sha256_verification_passes() -> Result<()> {
        let tmp = TempDirGuard::new("verify-before-drop-bak");
        let install = tmp.0.join("install");
        let stage = tmp.0.join("stage");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::create_dir_all(&stage)?;

        fs::write(pb.join("ProxyBridgeCore.dll"), b"core-old")?;
        fs::write(stage.join("ProxyBridgeCore.dll"), b"core-new")?;

        // Trigger a post-swap SHA-256 mismatch on ProxyBridgeCore.dll by corrupting its 3rd hash call:
        // 1=stage file, 2=existing target, 3=staged .new -> actually use a custom wrapper for precision.
        struct VerifyFailOps(MockOps, usize);
        impl MaintenanceOps for VerifyFailOps {
            fn read_pending_file_renames(&mut self) -> Result<Vec<PendingRenameEntry>> {
                self.0.read_pending_file_renames()
            }
            fn stop_install_processes(&mut self, d: &Path, p: Option<u32>, l: &mut MaintLogger) -> Result<()> {
                self.0.stop_install_processes(d, p, l)
            }
            fn stop_owned_verge_service(&mut self, d: &Path, l: &mut MaintLogger) -> ServiceCleanupResult {
                self.0.stop_owned_verge_service(d, l)
            }
            fn stop_owned_windivert(&mut self, d: &Path, del: bool, l: &mut MaintLogger) -> ServiceCleanupResult {
                self.0.stop_owned_windivert(d, del, l)
            }
            fn probe_dir_writable(&mut self, dir: &Path) -> io::Result<()> {
                self.0.probe_dir_writable(dir)
            }
            fn probe_writable(&mut self, path: &Path) -> io::Result<()> {
                self.0.probe_writable(path)
            }
            fn copy_file(&mut self, from: &Path, to: &Path) -> io::Result<u64> {
                self.0.copy_file(from, to)
            }
            fn rename_file(&mut self, from: &Path, to: &Path) -> io::Result<()> {
                self.0.rename_file(from, to)
            }
            fn remove_file(&mut self, path: &Path) -> io::Result<()> {
                self.0.remove_file(path)
            }
            fn hash_file(&mut self, path: &Path) -> Result<String> {
                if path.ends_with("ProxyBridgeCore.dll") {
                    self.1 += 1;
                    // 1st: stage file, 2nd: existing target before swap, 3rd: post-swap verification!
                    if self.1 == 3 {
                        assert!(
                            backup_file_path(path).exists(),
                            ".bak must still exist during post-swap SHA-256 verification"
                        );
                        return Ok("deadbeef".repeat(8));
                    }
                }
                sha256_file(path)
            }
            fn sleep(&mut self, d: Duration) {
                self.0.sleep(d);
            }
        }

        let mut ops = VerifyFailOps(MockOps::default(), 0);
        let mut logger = MaintLogger::new(None);
        let err = sync_files_with_ops(&install, &stage, None, None, &mut ops, &mut logger)
            .expect_err("post-swap SHA-256 mismatch must fail and roll back");
        assert!(err.to_string().contains("SHA-256 verification failed"));
        // Backup was preserved until verification, so old file was cleanly restored!
        assert_eq!(fs::read(pb.join("ProxyBridgeCore.dll"))?, b"core-old");
        assert!(!pb.join("ProxyBridgeCore.dll.bak").exists());
        Ok(())
    }

    #[test]
    fn maintenance_pause_does_not_create_dirs_in_emptied_install_dir_and_auto_expires() {
        let tmp = TempDirGuard::new("maint-pause");
        let emptied = tmp.0.join("emptied-install");
        assert!(!is_install_dir_maintenance_paused(&emptied));

        {
            let _guard = MaintenanceEventGuard::acquire(&emptied);
            assert!(is_install_dir_maintenance_paused(&emptied));
        }
        assert!(!is_install_dir_maintenance_paused(&emptied));

        write_maintenance_lock(&emptied, std::process::id());
        assert!(is_install_dir_maintenance_paused(&emptied));
        assert!(
            !emptied.exists(),
            "writing maintenance lock must not create folders inside an emptied install directory"
        );
        clear_maintenance_lock(&emptied);
        assert!(!is_install_dir_maintenance_paused(&emptied));

        // Stale PID with mismatched creation time must NOT permanently pause auto-respawn.
        let lock_path = shared_maintenance_lock_path(&emptied);
        fs::create_dir_all(lock_path.parent().expect("parent")).expect("mkdir");
        fs::write(
            &lock_path,
            serde_json::to_vec(&MaintenanceLock {
                owner_pid: std::process::id(),
                creation_time: 1,
            })
            .expect("serialize"),
        )
        .expect("write stale lock");
        assert!(!is_install_dir_maintenance_paused(&emptied));
        clear_maintenance_lock(&emptied);
    }

    #[test]
    fn uninstall_aborts_before_deleting_any_file_when_locked_and_preserves_on_upgrade() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt as _;

        let tmp = TempDirGuard::new("uninstall-strict");
        let install = tmp.0.join("install");
        let pb = install.join("resources").join("proxybridge");
        fs::create_dir_all(&pb)?;
        fs::write(install.join("clash-verge.exe"), b"exe")?;
        fs::write(pb.join("ProxyBridgeCore.dll"), b"core")?;
        fs::write(pb.join("WinDivert.dll"), b"dll")?;
        let sys_path = pb.join("WinDivert64.sys");
        fs::write(&sys_path, b"sys-locked")?;

        let mut ops = MockOps {
            driver_result: Some(ServiceCleanupResult::Stopped),
            ..MockOps::default()
        };
        let mut logger = MaintLogger::new(None);

        // Upgrade mode keeps ProxyBridge files untouched.
        let keep_res = cleanup_uninstall_with_ops(&install, None, true, &mut ops, &mut logger)?;
        assert_eq!(keep_res, UninstallOutcome::Completed { removed: Vec::new() });
        assert!(sys_path.exists());
        assert_eq!(ops.driver_stop_calls, vec![false]);

        // Hold an exclusive OS lock on WinDivert64.sys: full uninstall MUST abort BEFORE deleting ANY file!
        {
            let _exclusive_lock = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&sys_path)?;
            let err = cleanup_uninstall_with_ops(&install, None, false, &mut ops, &mut logger)
                .expect_err("locked file must abort full uninstall before deleting anything");
            assert!(err.to_string().contains("WinDivert64.sys"));
            assert!(pb.join("ProxyBridgeCore.dll").exists());
            assert!(pb.join("WinDivert.dll").exists());
            assert!(sys_path.exists());
            assert!(install.join("clash-verge.exe").exists());
        }

        // Once unlocked, full uninstall removes all ProxyBridge files synchronously.
        ops.driver_result = Some(ServiceCleanupResult::StoppedAndDeleted);
        let full_res = cleanup_uninstall_with_ops(&install, None, false, &mut ops, &mut logger)?;
        assert!(matches!(full_res, UninstallOutcome::Completed { removed } if removed.len() == 3));
        assert!(!pb.join("ProxyBridgeCore.dll").exists());
        assert!(!pb.join("WinDivert.dll").exists());
        assert!(!sys_path.exists());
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
        let outcome = sync_files_with_ops(&install, &stage, Some(&main_exe_src), None, &mut ops, &mut logger)?;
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
}
