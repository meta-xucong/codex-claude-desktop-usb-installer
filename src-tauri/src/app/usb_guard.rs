//! USB-bound launch guard for the offline Codex bundle.
//!
//! The manager stays a normal Tauri application.  A short-lived local copy of
//! the same executable is started with `--codex-usb-guard` and runs without a
//! window.  It owns a small lease file under `%LOCALAPPDATA%`; the lease
//! contains the removable-volume fingerprint and the exact PIDs started by
//! this product. The helper polls once per second and allows up to 60 seconds
//! to reverify the authorized USB volume and its license before stopping
//! protected processes. A rejected license is handled immediately.
//!
//! This is a product access gate, not a DRM boundary.  An unsigned license is
//! auto-enrolled on first run so a developer can assemble a bundle without a
//! signing service.  Release builds may provide `CODEX_USB_GUARD_PUBLIC_KEY_B64`
//! at compile time and ship a signed `usb-license.json`; signatures are then
//! verified before a lease is created.  No API key or private signing key is
//! ever written to the USB or local guard directory.

// The public non-Windows stubs keep cross-platform manager builds possible;
// the lease helper, process matching and removable-media scanner run on Windows.
#[cfg(target_os = "windows")]
use std::fs::OpenOptions;
use std::fs::{self, File};
#[cfg(target_os = "windows")]
use std::io::Write;
use std::io::{self, Read};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "windows")]
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::app::atomic_file;
use crate::errors::AppError;

use codex_usb_license as license_core;
pub use license_core::{
    UsbFingerprint, UsbLicense, ANCHOR_SCHEMA_V1, ANCHOR_SCHEMA_V2, ANCHOR_SCHEMA_V3,
    LICENSE_SCHEMA_VERSION, PRODUCT_ID,
};

#[cfg(not(feature = "usb-cdp-diagnostic"))]
pub const GUARD_ARG: &str = "--codex-usb-guard";
#[cfg(feature = "usb-cdp-diagnostic")]
pub const GUARD_ARG: &str = "--codex-usb-cdp-guard";
#[cfg(not(feature = "usb-cdp-diagnostic"))]
pub const GUARD_EXE_NAME: &str = "CodexUsbGuard.exe";
#[cfg(feature = "usb-cdp-diagnostic")]
pub const GUARD_EXE_NAME: &str = "CodexUsbCdpGuard.exe";
#[cfg(not(feature = "usb-cdp-diagnostic"))]
pub const GUARD_DIR_NAME: &str = "CodexUsbGuard";
#[cfg(feature = "usb-cdp-diagnostic")]
pub const GUARD_DIR_NAME: &str = "CodexUsbCdpDiagnosticGuard";
pub const USB_APPS_DIR_NAME: &str = "apps";
pub const USB_CODEX_DIR_NAME: &str = "Codex";
pub const USB_CONTENT_DIR_NAME: &str = "content";
pub const LICENSE_FILE_NAME: &str = "usb-license.json";
pub const LEASE_FILE_NAME: &str = "lease.json";
pub const STATUS_FILE_NAME: &str = "status.json";
pub const LOCK_FILE_NAME: &str = "guard.lock";
pub const POLL_INTERVAL_MS: u64 = 1_000;
pub const DISCONNECT_GRACE_MS: u64 = 60_000;
const LEASE_SCHEMA_VERSION: u32 = 1;
const STATUS_SCHEMA_VERSION: u32 = 1;
const USB_MANIFEST_POLICY_MAX_BYTES: u64 = 256 * 1024;
const GUARD_READY_TIMEOUT_MS: u64 = 5_000;
const AUTHORIZATION_RETRY_TIMEOUT_MS: u64 = 3_000;
const AUTHORIZATION_RETRY_INTERVAL_MS: u64 = 100;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(target_os = "windows")]
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
#[cfg(target_os = "windows")]
const PROCESS_TERMINATE: u32 = 0x0001;
#[cfg(target_os = "windows")]
const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
#[used]
static COMPILED_USB_POLICY_MARKER: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/codex-usb-policy-marker.txt"));
static SUPPRESS_STATUS_AFTER_UNINSTALL: AtomicBool = AtomicBool::new(false);
/// Keep prior authorized status hidden until this manager has checked its own medium.
static STARTUP_INTEGRITY: std::sync::Mutex<StartupIntegrity> =
    std::sync::Mutex::new(StartupIntegrity::Idle);

enum StartupIntegrity {
    Idle,
    Pending,
    Failed(String),
}

impl StartupIntegrity {
    fn finish(&mut self, result: &Result<UsbGuardStatus, AppError>) {
        *self = match result {
            Ok(_) => Self::Idle,
            Err(error) => Self::Failed(error.to_string()),
        };
    }

    fn visible_status(&self) -> Option<UsbGuardStatus> {
        let mut status = match self {
            Self::Idle => return None,
            Self::Pending => {
                let mut status = base_status("starting", "not-running");
                status.codex_block_reason = Some("正在确认 U 盘授权".to_string());
                status.message = "正在确认 U 盘授权".to_string();
                status
            }
            Self::Failed(error) => {
                let mut status = base_status("initialization-failed", "not-running");
                status.codex_block_reason = Some(error.clone());
                status.message = format!("U 盘看门狗初始化失败：{error}。请关闭管理器后重新打开；如仍失败，请查看日志。");
                status
            }
        };
        status.removable = true;
        Some(status)
    }
}

fn set_startup_integrity_pending(pending: bool) {
    *STARTUP_INTEGRITY.lock().unwrap_or_else(|error| error.into_inner()) =
        if pending { StartupIntegrity::Pending } else { StartupIntegrity::Idle };
}

/// Called only after the detached cleanup hand-off is accepted. Normal exit
/// callbacks must not recreate the very directory that the helper removes.
pub fn suppress_status_for_uninstall() {
    SUPPRESS_STATUS_AFTER_UNINSTALL.store(true, Ordering::SeqCst);
    remove_lease();
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManagedProcess {
    pub pid: u32,
    pub role: String,
    pub executable: Option<String>,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsbLease {
    pub schema_version: u32,
    pub product: String,
    pub lease_id: String,
    pub bundle_path: String,
    pub fingerprint: UsbFingerprint,
    /// Session snapshot fields prevent a later valid-looking replacement of
    /// the mutable license from being accepted by an already running manager.
    /// They are optional only so an older lease can be read and then replaced;
    /// formal signed gates reject a lease that lacks them.
    #[serde(default)]
    pub installation_id: Option<String>,
    #[serde(default)]
    pub key_id: Option<String>,
    #[serde(default)]
    pub license_digest: Option<String>,
    pub owner_pid: u32,
    pub managed_processes: Vec<ManagedProcess>,
    pub issued_at: String,
}

/// A renderer-friendly snapshot.  `status` is one of authorized, grace,
/// missing, mismatch, unsupported, disabled, or stopped.  `watchdog` is
/// running/not-running so a UI can distinguish a healthy gate from a stale
/// status file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsbGuardStatus {
    pub schema_version: u32,
    pub status: String,
    pub watchdog: String,
    pub removable: bool,
    pub drive_root: Option<String>,
    pub bundle_path: Option<String>,
    pub bundle_relative_path: Option<String>,
    pub signed: bool,
    /// missing / unsigned / valid / invalid / unknown / unknown-key / revoked
    #[serde(default = "default_signature_state")]
    pub signature_state: String,
    /// Whether Codex operations are currently permitted by the signed gate.
    /// The default is false for status files written by older managers.
    #[serde(default)]
    pub codex_allowed: bool,
    #[serde(default)]
    pub codex_block_reason: Option<String>,
    /// Last locally verified remote-revocation decision. This is display and
    /// operation-routing state only; every backend gate revalidates signed
    /// receipts before performing a protected action.
    #[serde(default = "default_revocation_state")]
    pub revocation_state: String,
    #[serde(default)]
    pub revocation_state_version: Option<u64>,
    /// True only for the restricted USB payload reinstall path after a newer
    /// signed active receipt reactivates a bundle with missing managed files.
    #[serde(default)]
    pub reinstall_allowed: bool,
    pub last_checked_at_ms: u64,
    pub missing_since_ms: Option<u64>,
    pub countdown_seconds: Option<u64>,
    pub managed_processes: Vec<ManagedProcess>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisconnectDecision {
    pub missing_since_ms: Option<u64>,
    pub expired: bool,
    pub countdown_seconds: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct UsbObservation {
    pub removable: bool,
    pub drive_root: Option<String>,
    pub bundle_path: String,
    pub fingerprint: Option<UsbFingerprint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedUsbAuthorization {
    lease_id: Option<uuid::Uuid>,
    pub bundle_root: PathBuf,
    pub codex_root: PathBuf,
    pub fingerprint: UsbFingerprint,
    pub direct_entry_required: bool,
    pub installation_id: String,
    pub key_id: String,
    pub license_digest: String,
    pub checked_at_ms: u64,
}

/// A revoked decision discovered while an updater owns the installation
/// transaction lock must be acted on only after that lock is released.
#[derive(Debug, Clone)]
pub(crate) struct DeferredRevocationCleanup {
    observation: UsbObservation,
    bundle_root: PathBuf,
    license: UsbLicense,
    fingerprint: UsbFingerprint,
    state_version: u64,
    conflict: bool,
    phase: String,
}

#[derive(Debug, Clone)]
pub(crate) enum ReinstallGateOutcome {
    Authorized(Box<SignedUsbAuthorization>),
    DeferredCleanup(Box<DeferredRevocationCleanup>),
}

impl DeferredRevocationCleanup {
    pub(crate) fn cleanup_and_reject(self) -> Result<SignedUsbAuthorization, AppError> {
        #[cfg(target_os = "windows")]
        {
            let _ = revoke_and_cleanup_with_retry(
                &self.observation,
                &self.bundle_root,
                &self.license,
                &self.fingerprint,
                self.state_version,
                self.conflict,
            );
        }
        Err(engine(format!(
            "usb_reinstall_revoked phase={}: 服务器状态仍为已作废",
            self.phase
        )))
    }
}

/// Startup may continue into a restricted manager UI when the immutable USB
/// bundle is authentic but its mutable authorization metadata is missing or
/// invalid. The normal path first exposes a local read-only shell while the
/// expensive immutable scan is pending; no Codex operation, prerequisite,
/// recovery, or shortcut write is allowed in that state. Structural/media
/// failures still return `Err` and abort before Tauri side effects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupPreflight {
    Ready,
    IntegrityPending {
        reason: String,
    },
    /// A signed USB revocation/registration condition was checked before
    /// startup side effects. The manager shell may continue, but no Codex
    /// lease or operation is enabled until the manager worker resolves it.
    RevocationPending {
        reason: String,
    },
    AuthorizationBlocked {
        reason: String,
    },
}

impl StartupPreflight {
    pub fn is_authorization_blocked(&self) -> bool {
        matches!(self, Self::AuthorizationBlocked { .. })
    }

    pub fn is_integrity_pending(&self) -> bool {
        matches!(
            self,
            Self::IntegrityPending { .. } | Self::RevocationPending { .. }
        )
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ready => None,
            Self::IntegrityPending { reason }
            | Self::RevocationPending { reason }
            | Self::AuthorizationBlocked { reason } => Some(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StartupGuardPlan {
    establish_lease: bool,
    prepare_or_start_helper: bool,
    clear_current_lease: bool,
    preserve_current_manager: bool,
    codex_allowed: bool,
}

fn startup_guard_plan(policy_signed_required: bool, license_is_signed: bool) -> StartupGuardPlan {
    if policy_signed_required && !license_is_signed {
        StartupGuardPlan {
            establish_lease: false,
            prepare_or_start_helper: false,
            clear_current_lease: true,
            preserve_current_manager: true,
            codex_allowed: false,
        }
    } else {
        StartupGuardPlan {
            establish_lease: true,
            prepare_or_start_helper: true,
            clear_current_lease: false,
            preserve_current_manager: false,
            codex_allowed: license_is_signed,
        }
    }
}

fn default_signature_state() -> String {
    "unknown".to_string()
}

/// Local data paths used by the USB portable edition. Program and managed
/// content live on the removable bundle; Codex configuration has a dedicated
/// local home so USB permissions never change the user's normal Codex config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbLocalDataPaths {
    pub codex_home: PathBuf,
    pub roaming_app_data: PathBuf,
    pub local_app_data: PathBuf,
    pub user_profile: Option<PathBuf>,
    pub user_sid: Option<String>,
}

fn engine(message: impl Into<String>) -> AppError {
    AppError::Engine(format!("USB 看门狗：{}", message.into()))
}

const COMPILETIME_PUBLIC_KEY_B64: Option<&str> = option_env!("CODEX_USB_GUARD_PUBLIC_KEY_B64");
const COMPILETIME_PUBLIC_KEY_ID: Option<&str> = option_env!("CODEX_USB_GUARD_PUBLIC_KEY_ID");

#[cfg(test)]
thread_local! {
    static TEST_LICENSE_PUBLIC_KEYS: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
struct TestLicensePublicKeyScope {
    previous_len: usize,
}

#[cfg(test)]
impl Drop for TestLicensePublicKeyScope {
    fn drop(&mut self) {
        TEST_LICENSE_PUBLIC_KEYS.with(|keys| keys.borrow_mut().truncate(self.previous_len));
    }
}

#[cfg(test)]
fn test_license_public_key_for(key_id: &str) -> Option<(String, String)> {
    TEST_LICENSE_PUBLIC_KEYS.with(|keys| {
        keys.borrow()
            .iter()
            .rev()
            .find(|(candidate, _)| candidate == key_id)
            .cloned()
    })
}

#[cfg(test)]
pub(crate) fn test_license_public_key_config(key_id: &str) -> Option<(String, String)> {
    test_license_public_key_for(key_id)
}

/// Temporarily supplies the public half of a test signing key as if it were
/// embedded in this test build. Thread-local RAII keeps parallel tests from
/// sharing or leaking key configuration, including when the action panics.
#[cfg(test)]
pub(crate) fn with_test_license_public_key<T>(
    key_id: &str,
    public_key_b64: &str,
    action: impl FnOnce() -> T,
) -> T {
    let previous_len = TEST_LICENSE_PUBLIC_KEYS.with(|keys| {
        let mut keys = keys.borrow_mut();
        let previous_len = keys.len();
        keys.push((key_id.to_string(), public_key_b64.to_string()));
        previous_len
    });
    let scope = TestLicensePublicKeyScope { previous_len };
    let result = action();
    drop(scope);
    result
}

/// Formal release policy is compile-time only.  An environment variable may
/// select the same policy for a locally reproduced build, but never weakens a
/// binary compiled with signed-required.
pub fn signed_required() -> bool {
    cfg!(feature = "signed-required")
        || option_env!("CODEX_USB_GUARD_POLICY").is_some_and(|value| value == "SignedRequired")
}

pub fn policy_name() -> &'static str {
    if signed_required() {
        "SignedRequired"
    } else {
        "DevelopmentAutoEnroll"
    }
}

/// The release builder writes the compile-time USB policy into the immutable
/// usb-manifest.  Keep this check separate from the cryptographic bundle
/// verifier so a development manager can never auto-enrol a license into a
/// formal Bundle merely because it was copied beside that Bundle.
fn validate_bundle_policy_binding(bundle_root: &Path) -> Result<(), AppError> {
    let path = bundle_root.join("usb-manifest.json");
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| engine(format!("读取 USB 联合清单失败：{error}")))?;
    if !metadata.is_file()
        || path_has_reparse_point(&path)?
        || metadata.len() > USB_MANIFEST_POLICY_MAX_BYTES
    {
        return Err(engine("USB 联合清单不是可核验的普通文件"));
    }
    let bytes =
        fs::read(&path).map_err(|error| engine(format!("读取 USB 联合清单失败：{error}")))?;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| engine(format!("USB 联合清单 JSON 无效：{error}")))?;
    let Some(declared) = manifest
        .pointer("/usbGuard/signing/policy")
        .and_then(serde_json::Value::as_str)
    else {
        return Err(engine(
            "usb_policy_missing：USB 联合清单缺少 usbGuard.signing.policy，拒绝自动注册或授权",
        ));
    };
    if !matches!(declared, "SignedRequired" | "DevelopmentAutoEnroll") {
        return Err(engine(format!(
            "usb_policy_invalid：USB 联合清单声明了未知策略：{declared}"
        )));
    }
    let expected = policy_name();
    if declared != expected {
        return Err(engine(format!(
            "usb_policy_mismatch：管理器策略 {expected} 与 USB 联合清单策略 {declared} 不一致；已禁止自动注册和受保护操作"
        )));
    }
    Ok(())
}

fn verify_runtime_bundle_integrity(
    bundle_root: &Path,
) -> Result<crate::app::usb_bundle::BundleIntegrityReport, AppError> {
    if signed_required() {
        crate::app::usb_bundle::verify_signed_runtime_bundle(bundle_root)
    } else {
        crate::app::usb_bundle::verify_runtime_components(bundle_root)
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

/// Normalize a Windows volume root to `X:\\`.  Returning `None` for UNC or
/// relative paths prevents a copied bundle from accidentally being treated as
/// a removable volume.
pub fn normalize_drive_root(input: &str) -> Option<String> {
    let raw = input.trim().replace('/', "\\");
    // `std::fs::canonicalize` returns verbatim DOS paths on Windows. Treat
    // `\\?\C:\...` / `\\.\C:\...` as the same local volume, while still
    // rejecting verbatim UNC and volume-GUID namespaces.
    let raw = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\\.\"))
        .unwrap_or(&raw);
    let bytes = raw.as_bytes();
    if bytes.len() < 3 || bytes[1] != b':' || bytes[2] != b'\\' || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    Some(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()))
}

/// Normalize an absolute local DOS path without using its text representation
/// as an authorization identity.  Existing paths are canonicalized by the
/// caller first; this final lexical pass removes verbatim prefixes, repeated
/// separators and `.` while rejecting drive-relative paths and `..` escapes.
fn normalize_bundle_path(input: &str) -> Option<String> {
    let raw = input.trim().replace('/', "\\");
    let raw = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\\.\"))
        .unwrap_or(&raw);
    let root = normalize_drive_root(raw)?;
    let mut parts = Vec::new();
    for part in raw[3..].split('\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') || part.contains('\0') {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        Some(root)
    } else {
        Some(format!("{root}{}", parts.join("\\")))
    }
}

/// Build the bundle path found on a scanned drive from validated components.
/// `drive_root` already owns the one separator after `X:`; the relative path
/// must never add another one by raw string concatenation.
fn bundle_path_on_drive(drive_root: &str, relative: &str) -> Option<String> {
    let root = normalize_drive_root(drive_root)?;
    let candidate = format!("{root}{}", relative.replace('/', "\\"));
    normalize_bundle_path(&candidate)
}

fn observed_drive_root(path: &Path) -> Result<String, AppError> {
    // The final leaf (notably `~/.codex`) may not exist on a clean machine.
    // Resolve the nearest existing ancestor so a redirected/junction-backed
    // profile cannot masquerade as a C: path while physically landing on USB.
    let mut candidate = Some(path);
    while let Some(current) = candidate {
        match fs::canonicalize(current) {
            Ok(resolved) => {
                return normalize_drive_root(&resolved.to_string_lossy()).ok_or_else(|| {
                    engine(format!(
                        "本机数据目录解析后不是本地 Windows 盘路径：{} -> {}",
                        path.display(),
                        resolved.display()
                    ))
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                candidate = current.parent();
            }
            Err(error) => {
                return Err(engine(format!(
                    "无法核验本机数据目录的真实位置 {}：{error}",
                    path.display()
                )));
            }
        }
    }
    Err(engine(format!(
        "本机数据目录没有可核验的现有父目录：{}",
        path.display()
    )))
}

/// Return a lower-case, slash-separated path below a volume root.  It is
/// intentionally independent of the host OS so the identity remains stable
/// in tests running on Linux/macOS.
pub fn bundle_relative_path(bundle_path: &str, drive_root: &str) -> Option<String> {
    let path = normalize_bundle_path(bundle_path)?;
    let root = normalize_drive_root(drive_root)?;
    let path_lower = path.to_ascii_lowercase();
    let root_lower = root.to_ascii_lowercase();
    if !path_lower.starts_with(&root_lower) {
        return None;
    }
    let relative_text = path[root.len()..].replace('\\', "/");
    let relative = relative_text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    if relative.contains(&"..") {
        return None;
    }
    Some(relative.join("/").to_ascii_lowercase())
}

pub fn is_supported_anchor_schema(anchor_schema: u32) -> bool {
    license_core::is_supported_anchor_schema(anchor_schema)
}

pub fn fingerprints_match(expected: &UsbFingerprint, actual: &UsbFingerprint) -> bool {
    license_core::fingerprints_match(expected, actual)
}

fn fingerprint_excerpt(value: &str) -> String {
    value.chars().take(12).collect()
}

/// Validate the current physical observation against the manager-owned lease.
/// Full paths are deliberately diagnostic-only: Windows can represent one
/// object as `D:\foo`, `D:\\foo`, `\\?\D:\foo`, different case, or an 8.3
/// spelling.  The stable volume serial + bundle-relative path + anchor digest
/// is the authorization identity.
fn validate_lease_observation(
    lease: &UsbLease,
    observation: &UsbObservation,
    owner_pid: u32,
) -> Result<(), AppError> {
    if lease.schema_version != LEASE_SCHEMA_VERSION || lease.product != PRODUCT_ID {
        return Err(engine("U 盘租约版本或产品标识不匹配"));
    }
    if lease.owner_pid != owner_pid {
        return Err(engine(format!(
            "U 盘租约不属于当前安装器进程（leasePid={} currentPid={owner_pid}）",
            lease.owner_pid
        )));
    }
    let actual = observation
        .fingerprint
        .as_ref()
        .ok_or_else(|| engine("当前安装器目录不在可移动 U 盘上"))?;
    if !is_supported_anchor_schema(lease.fingerprint.anchor_schema)
        || !is_supported_anchor_schema(actual.anchor_schema)
    {
        return Err(engine("租约锚点版本不兼容"));
    }
    if !fingerprints_match(&lease.fingerprint, actual) {
        return Err(engine(format!(
            "当前安装器与租约的 U 盘指纹不一致（currentPath={} leasePath={} currentSerial={} leaseSerial={} currentRelative={} leaseRelative={} currentAnchorSchema={} leaseAnchorSchema={} currentAnchor={} leaseAnchor={}）",
            observation.bundle_path,
            lease.bundle_path,
            actual.volume_serial,
            lease.fingerprint.volume_serial,
            actual.bundle_relative_path,
            lease.fingerprint.bundle_relative_path,
            actual.anchor_schema,
            lease.fingerprint.anchor_schema,
            fingerprint_excerpt(&actual.anchor_sha256),
            fingerprint_excerpt(&lease.fingerprint.anchor_sha256),
        )));
    }
    Ok(())
}

fn validate_lease_license_snapshot(
    lease: &UsbLease,
    license: &UsbLicense,
    current_digest: impl FnOnce() -> Result<String, AppError>,
) -> Result<(), AppError> {
    if let Some(expected) = lease.installation_id.as_deref() {
        if expected != license.installation_id {
            return Err(engine(
                "usb_toctou_changed：当前许可证 installationId 与本会话快照不一致",
            ));
        }
    }
    if let Some(expected) = lease.key_id.as_deref() {
        if Some(expected) != license.key_id.as_deref() {
            return Err(engine(
                "usb_toctou_changed：当前许可证 keyId 与本会话快照不一致",
            ));
        }
    }
    if let Some(expected) = lease.license_digest.as_deref() {
        let actual = current_digest()?;
        if !expected.eq_ignore_ascii_case(&actual) {
            return Err(engine(
                "usb_toctou_changed：当前许可证摘要与本会话快照不一致",
            ));
        }
    }
    Ok(())
}

/// Pure disconnect state transition used by the helper and unit-tested without
/// Windows device APIs.  `grace_ms` is injected to make boundary tests fast.
pub fn next_disconnect_state(
    missing_since_ms: Option<u64>,
    present: bool,
    now: u64,
    grace_ms: u64,
) -> DisconnectDecision {
    let since = missing_since_ms.unwrap_or(now);
    let deadline = since.saturating_add(grace_ms);
    if present && (missing_since_ms.is_none() || now < deadline) {
        return DisconnectDecision {
            missing_since_ms: None,
            expired: false,
            countdown_seconds: None,
        };
    }
    if now >= deadline {
        return DisconnectDecision {
            missing_since_ms: Some(since),
            expired: true,
            countdown_seconds: Some(0),
        };
    }
    let remaining = deadline - now;
    DisconnectDecision {
        missing_since_ms: Some(since),
        expired: false,
        countdown_seconds: Some((remaining.saturating_add(999)) / 1_000),
    }
}

fn map_license_error(error: license_core::LicenseError) -> AppError {
    match error {
        license_core::LicenseError::FingerprintMismatch => engine("许可证：指纹不匹配"),
        license_core::LicenseError::InvalidProduct { .. } => engine("许可证：产品标识不匹配"),
        error => engine(format!("许可证：{error}")),
    }
}

/// These adapters deliberately delegate serialization, validation and
/// cryptography to the shared core crate. The manager owns only policy and
/// Windows observation; it must not grow a second signing format.
pub fn unsigned_license_payload(license: &UsbLicense) -> Result<Vec<u8>, AppError> {
    license_core::unsigned_license_payload(license).map_err(map_license_error)
}

pub fn legacy_unsigned_license_payload(license: &UsbLicense) -> Result<Vec<u8>, AppError> {
    license_core::legacy_unsigned_license_payload(license).map_err(map_license_error)
}

pub fn verify_signature_with_key(
    license: &UsbLicense,
    public_key_b64: &str,
) -> Result<(), AppError> {
    license_core::verify_signature_with_key(license, public_key_b64).map_err(map_license_error)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfiguredUsbKey {
    key_id: String,
    public_key_b64: String,
    #[serde(default)]
    revoked: bool,
}

fn decode_configured_public_key(value: &str, label: &str) -> Result<Vec<u8>, AppError> {
    let decoded = BASE64
        .decode(value.trim())
        .map_err(|error| engine(format!("{label} Base64 无效: {error}")))?;
    if decoded.len() != 32 {
        return Err(engine(format!("{label} 必须是 32 字节 Ed25519 公钥")));
    }
    Ok(decoded)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveKeyBinding {
    Matched,
    MissingActiveKeyId,
    MissingLicenseKeyId,
    InvalidActiveKeyId,
    InvalidLicenseKeyId,
    Mismatch,
}

fn active_key_binding_state(
    active_key_id: Option<&str>,
    license_key_id: Option<&str>,
) -> ActiveKeyBinding {
    let Some(active_key_id) = active_key_id else {
        return ActiveKeyBinding::MissingActiveKeyId;
    };
    if license_core::validate_key_id(active_key_id).is_err() {
        return ActiveKeyBinding::InvalidActiveKeyId;
    }
    let Some(license_key_id) = license_key_id else {
        return ActiveKeyBinding::MissingLicenseKeyId;
    };
    if license_core::validate_key_id(license_key_id).is_err() {
        return ActiveKeyBinding::InvalidLicenseKeyId;
    }
    if active_key_id == license_key_id {
        ActiveKeyBinding::Matched
    } else {
        ActiveKeyBinding::Mismatch
    }
}

fn require_active_key_binding<'a>(
    active_key_id: Option<&'a str>,
    license_key_id: Option<&str>,
) -> Result<&'a str, AppError> {
    match active_key_binding_state(active_key_id, license_key_id) {
        ActiveKeyBinding::Matched => Ok(active_key_id.expect("matched key binding has active id")),
        ActiveKeyBinding::MissingActiveKeyId => Err(engine(
            "签名许可证验证缺少编译期 CODEX_USB_GUARD_PUBLIC_KEY_ID",
        )),
        ActiveKeyBinding::MissingLicenseKeyId => Err(engine("正式签名许可证缺少 keyId")),
        ActiveKeyBinding::InvalidActiveKeyId => Err(engine("编译期 active keyId 不是合法 keyId")),
        ActiveKeyBinding::InvalidLicenseKeyId => Err(engine("正式签名许可证包含非法 keyId")),
        ActiveKeyBinding::Mismatch => Err(engine(format!(
            "USB 许可证 keyId 与当前编译期 active keyId 不一致: {}",
            license_key_id.unwrap_or_default()
        ))),
    }
}

fn configured_key_for(license: &UsbLicense) -> Result<Option<String>, AppError> {
    if license.signature.is_none() {
        return Ok(None);
    }

    #[cfg(test)]
    if let Some((test_key_id, public_key)) = license
        .key_id
        .as_deref()
        .and_then(test_license_public_key_for)
    {
        let active_key_id =
            require_active_key_binding(Some(&test_key_id), license.key_id.as_deref())?;
        decode_configured_public_key(&public_key, "测试 USB 公钥")?;
        if active_key_id != test_key_id {
            return Err(engine("测试 USB 公钥 keyId 不匹配"));
        }
        return Ok(Some(public_key.trim().to_string()));
    }

    let active_key_id =
        require_active_key_binding(COMPILETIME_PUBLIC_KEY_ID, license.key_id.as_deref())?;
    let compiletime_public_key = COMPILETIME_PUBLIC_KEY_B64;
    let compiletime_public_key_bytes = compiletime_public_key
        .map(|value| decode_configured_public_key(value, "编译期 USB 公钥"))
        .transpose()?;

    if let Some(raw_keyring) = option_env!("CODEX_USB_GUARD_KEYRING_JSON") {
        let keyring = serde_json::from_str::<Vec<ConfiguredUsbKey>>(raw_keyring)
            .map_err(|error| engine(format!("构建内置 USB 公钥环无效: {error}")))?;
        let key = keyring
            .into_iter()
            .find(|entry| entry.key_id == active_key_id)
            .ok_or_else(|| {
                engine(format!(
                    "USB 许可证 active keyId 未被当前构建公钥环配置: {active_key_id}"
                ))
            })?;
        if key.revoked {
            return Err(engine(format!(
                "USB 许可证 active keyId 已撤销: {active_key_id}"
            )));
        }
        let keyring_public_key_bytes =
            decode_configured_public_key(&key.public_key_b64, "USB 公钥环 active 公钥")?;
        if let Some(compiletime_public_key_bytes) = &compiletime_public_key_bytes {
            if keyring_public_key_bytes != *compiletime_public_key_bytes {
                return Err(engine(format!(
                    "USB 公钥环 active keyId 与编译期 USB 公钥不一致: {active_key_id}"
                )));
            }
        }
        return Ok(Some(key.public_key_b64.trim().to_string()));
    }
    let Some(public_key) = compiletime_public_key else {
        return Err(engine(
            "许可证带签名，但当前构建没有配置 USB 公钥；请使用 SignedRequired 配置构建",
        ));
    };
    let _ = compiletime_public_key_bytes
        .as_ref()
        .ok_or_else(|| engine("许可证带签名，但构建公钥为空"))?;
    Ok(Some(public_key.trim().to_string()))
}

pub(crate) fn license_public_key_for(license: &UsbLicense) -> Result<Option<String>, String> {
    configured_key_for(license).map_err(|error| error.to_string())
}

pub fn validate_license(license: &UsbLicense, expected: &UsbFingerprint) -> Result<bool, AppError> {
    // A signed license must resolve to the active, non-revoked key. The core
    // checks both the fingerprint and the signature with that key in one pass.
    let key = configured_key_for(license)?;
    license_core::validate_license(license, expected, key.as_deref()).map_err(map_license_error)
}

pub fn new_unsigned_license(fingerprint: UsbFingerprint) -> UsbLicense {
    license_core::new_unsigned_license(fingerprint, now_ms())
}

pub fn raw_anchor_sha256(bundle_root: &Path) -> Result<String, AppError> {
    license_core::raw_anchor_sha256(bundle_root).map_err(map_license_error)
}

pub fn canonical_anchor_sha256(bundle_root: &Path) -> Result<String, AppError> {
    license_core::canonical_anchor_sha256(bundle_root).map_err(map_license_error)
}

pub fn stable_anchor_sha256_from_bytes(
    manifest_bytes: &[u8],
    usb_manifest_bytes: &[u8],
    checksum_bytes: &[u8],
) -> Result<String, AppError> {
    license_core::stable_anchor_sha256_from_bytes(
        manifest_bytes,
        usb_manifest_bytes,
        checksum_bytes,
    )
    .map_err(map_license_error)
}

pub fn bundle_anchor_schema(bundle_root: &Path) -> Result<u32, AppError> {
    license_core::bundle_anchor_schema(bundle_root).map_err(map_license_error)
}

pub fn anchor_sha256(bundle_root: &Path) -> Result<String, AppError> {
    license_core::anchor_sha256(bundle_root).map_err(map_license_error)
}

fn bundle_root_for_executable(executable: &Path) -> Option<PathBuf> {
    if let Some((layout, _)) = super::usb_manager_update::overlay() {
        return Some(layout.root.clone());
    }
    let parent = executable.parent()?.to_path_buf();
    if parent.join("manifest.json").is_file() && parent.join("payload").is_dir() {
        return Some(parent);
    }
    if parent.file_name().and_then(|name| name.to_str()) == Some("resources") {
        let root = parent.parent()?.to_path_buf();
        if root.join("manifest.json").is_file() {
            return Some(root);
        }
    }
    None
}

/// Return the exact fixed-bundle directory containing the running manager.
/// No renderer-supplied path participates in this decision.
pub fn current_bundle_root() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::current_exe()
            .ok()
            .and_then(|path| bundle_root_for_executable(&path))
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

pub fn usb_codex_root(bundle_root: &Path) -> PathBuf {
    bundle_root.join(USB_APPS_DIR_NAME).join(USB_CODEX_DIR_NAME)
}

pub fn usb_content_root(bundle_root: &Path) -> PathBuf {
    bundle_root.join(USB_CONTENT_DIR_NAME)
}

pub fn current_usb_codex_root() -> Option<PathBuf> {
    current_bundle_root().map(|root| usb_codex_root(&root))
}

pub fn current_usb_content_root() -> Option<PathBuf> {
    current_bundle_root().map(|root| usb_content_root(&root))
}

fn license_path(bundle_root: &Path) -> PathBuf {
    bundle_root.join(LICENSE_FILE_NAME)
}

fn read_license(bundle_root: &Path) -> Result<Option<UsbLicense>, AppError> {
    let path = license_path(bundle_root);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path).map_err(|error| engine(format!("读取许可证失败: {error}")))?;
    decode_usb_license(&bytes).map(Some)
}

fn decode_usb_license(bytes: &[u8]) -> Result<UsbLicense, AppError> {
    serde_json::from_slice(bytes).map_err(|error| engine(format!("许可证 JSON 无效: {error}")))
}

fn write_license(bundle_root: &Path, license: &UsbLicense) -> Result<(), AppError> {
    let bytes = serde_json::to_vec_pretty(license)
        .map_err(|error| engine(format!("序列化许可证失败: {error}")))?;
    let path = license_path(bundle_root);
    atomic_file::write_atomic(&path, &bytes)
        .map_err(|error| engine(format!("写入许可证失败: {error}")))?;
    // usb-license.json is mutable manager state and is intentionally outside
    // SHA256SUMS. Do not leave the atomic writer's backup in a successful
    // bundle: the bundle verifier treats backup files as interrupted state.
    let _ = fs::remove_file(atomic_file::backup_path(&path));
    Ok(())
}

fn local_guard_dir() -> Result<PathBuf, AppError> {
    if let Some(root) = std::env::var_os("LOCALAPPDATA") {
        return Ok(PathBuf::from(root).join(GUARD_DIR_NAME));
    }
    directories::BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join(GUARD_DIR_NAME))
        .ok_or_else(|| engine("无法确定本地看门狗目录"))
}

fn guard_path(name: &str) -> Result<PathBuf, AppError> {
    let path = local_guard_dir()?.join(name);
    codex_win_engine::validate_cleanup_path(&path).map_err(|error| engine(error.to_string()))?;
    Ok(path)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), AppError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| engine(format!("写入 {} 序列化失败: {error}", path.display())))?;
    atomic_file::write_atomic(path, &bytes)
        .map_err(|error| engine(format!("写入 {} 失败: {error}", path.display())))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    atomic_file::read_with_recovery(path).0
}

fn status_message(status: &str) -> String {
    match status {
        "authorized" => "U 盘已验证，看门狗运行中".to_string(),
        "grace" => "正在重新核验授权 U 盘".to_string(),
        "missing" => "未检测到授权 U 盘，已停止受保护进程".to_string(),
        "mismatch" => "检测到 U 盘，但设备或目录指纹不匹配".to_string(),
        "unsupported" => "当前启动位置不是可移动 U 盘".to_string(),
        "stopped" => "U 盘看门狗已停止".to_string(),
        _ => "U 盘看门狗不可用".to_string(),
    }
}

fn base_status(status: &str, watchdog: &str) -> UsbGuardStatus {
    UsbGuardStatus {
        schema_version: STATUS_SCHEMA_VERSION,
        status: status.to_string(),
        watchdog: watchdog.to_string(),
        removable: false,
        drive_root: None,
        bundle_path: None,
        bundle_relative_path: None,
        signed: false,
        signature_state: if signed_required() {
            "missing".to_string()
        } else {
            "unsigned-development".to_string()
        },
        codex_allowed: false,
        codex_block_reason: None,
        revocation_state: default_revocation_state(),
        revocation_state_version: None,
        reinstall_allowed: false,
        last_checked_at_ms: now_ms(),
        missing_since_ms: None,
        countdown_seconds: None,
        managed_processes: Vec::new(),
        message: status_message(status),
    }
}

fn default_revocation_state() -> String {
    "not-applicable".to_string()
}

fn mark_invalid_license(status: &mut UsbGuardStatus, detail: String) {
    status.signature_state = "invalid".to_string();
    status.codex_block_reason = Some(detail.clone());
    status.message = detail;
}

pub fn disabled_status() -> UsbGuardStatus {
    let mut status = base_status("disabled", "not-running");
    status.message = "当前平台不是 Windows，U 盘绑定未启用".to_string();
    status
}

fn status_path() -> Result<PathBuf, AppError> {
    guard_path(STATUS_FILE_NAME)
}

fn lease_path() -> Result<PathBuf, AppError> {
    guard_path(LEASE_FILE_NAME)
}

fn lock_path() -> Result<PathBuf, AppError> {
    guard_path(LOCK_FILE_NAME)
}

pub fn current_status() -> UsbGuardStatus {
    let status = stored_status();
    #[cfg(windows)]
    if guard_required() && status.status == "authorized" {
        return mask_stale_authorized_status(status, read_lease().is_some(), guard_helper_is_live());
    }
    status
}

fn stored_status() -> UsbGuardStatus {
    if guard_required() {
        if let Some(status) = STARTUP_INTEGRITY.lock()
            .unwrap_or_else(|error| error.into_inner()).visible_status()
        {
            return status;
        }
    }
    status_path()
        .ok()
        .and_then(|path| read_json::<UsbGuardStatus>(&path))
        .unwrap_or_else(|| {
            if cfg!(target_os = "windows") {
                base_status("stopped", "not-running")
            } else {
                disabled_status()
            }
        })
}

#[cfg(windows)]
fn usb_layout_seen(seen: &AtomicBool, detect: impl FnOnce() -> bool) -> bool {
    if seen.load(Ordering::Relaxed) {
        return true;
    }
    if detect() {
        seen.store(true, Ordering::Relaxed);
        return true;
    }
    seen.load(Ordering::Relaxed)
}

/// Only the fixed USB layout is mandatory-bound.  A normal installed manager
/// (which has no sibling `manifest.json` + `payload` directory) keeps the
/// existing online/historical Windows behavior.
pub fn guard_required() -> bool {
    #[cfg(target_os = "windows")]
    {
        // Remember only that this process must enforce USB binding. The volume,
        // license and watchdog are observed separately for authorization.
        static SEEN: AtomicBool = AtomicBool::new(false);
        usb_layout_seen(&SEEN, || current_bundle_root().is_some())
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Return the observed physical drive root containing the running USB bundle.
/// It is derived from the current executable and canonicalized through the
/// same observation path as the lease, never from renderer-supplied text.
pub fn current_bundle_volume_root() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let bundle_root = current_bundle_root()?;
        let observation = observe_bundle(&bundle_root).ok()?;
        let root = observation.drive_root?;
        Some(PathBuf::from(root))
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
fn path_has_reparse_point(path: &Path) -> Result<bool, AppError> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(engine(format!(
            "读取 U 盘程序目录属性失败 {}: {error}",
            path.display()
        ))),
    }
}

#[cfg(not(target_os = "windows"))]
fn path_has_reparse_point(_path: &Path) -> Result<bool, AppError> {
    Ok(false)
}

fn license_digest(bundle_root: &Path) -> Result<String, AppError> {
    let bytes = fs::read(license_path(bundle_root))
        .map_err(|error| engine(format!("读取许可证摘要失败: {error}")))?;
    Ok(license_digest_from_bytes(&bytes))
}

fn license_digest_from_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Capability content is independent from the formal Codex signature. It
/// still requires the live removable-volume lease and physical re-observation,
/// but a development bundle may use the documented unsigned license.
pub fn require_usb_content_access(phase: &str) -> Result<(), AppError> {
    if !guard_required() {
        return Ok(());
    }
    // Do not trust a stale authorized status while the asynchronous startup
    // integrity scan is still pending. This gate intentionally accepts an
    // unsigned development lease, but it still requires the live lease and
    // watchdog that prove this process completed startup authorization.
    require_authorized().map_err(|error| {
        engine(format!(
            "usb_watchdog_not_ready phase={phase}：能力包操作尚未获得活动 U 盘租约：{error}"
        ))
    })?;
    let bundle = current_bundle_root().ok_or_else(|| {
        engine(format!(
            "usb_data_boundary phase={phase}：无法确定当前 USB bundle"
        ))
    })?;
    validate_bundle_policy_binding(&bundle).map_err(|error| {
        engine(format!(
            "usb_policy_gate phase={phase}：能力包操作被策略互锁拒绝：{error}"
        ))
    })?;
    let observation = observe_bundle(&bundle).map_err(|error| {
        engine(format!(
            "usb_data_boundary phase={phase}：现场 U 盘复核失败：{error}"
        ))
    })?;
    let fingerprint = observation.fingerprint.as_ref().ok_or_else(|| {
        engine(format!(
            "usb_not_ntfs phase={phase}：能力包只允许从可移动 NTFS U 盘读取"
        ))
    })?;
    let integrity = super::usb_bundle::verify_runtime_components(&bundle)
    .map_err(|error| engine(format!("usb_bundle_integrity_failed phase={phase}：{error}")))?;
    if !integrity
        .anchor_sha256
        .eq_ignore_ascii_case(&fingerprint.anchor_sha256)
    {
        return Err(engine(format!(
            "usb_anchor_mismatch phase={phase}：能力包所在 Bundle 已变化"
        )));
    }
    let content = usb_content_root(&bundle);
    if !content.is_dir() || path_has_reparse_point(&content)? {
        return Err(engine(format!(
            "usb_data_boundary phase={phase}：能力包目录不可用：{}",
            content.display()
        )));
    }
    log::debug!(
        "USB content gate passed phase={phase} bundle={} serial={} relative={}",
        bundle.display(),
        fingerprint.volume_serial,
        fingerprint.bundle_relative_path
    );
    Ok(())
}

/// Full signed-bundle gate for protected operations that can change the installation.
/// Ordinary Open uses installed_launch_authorization after manager startup verification.
pub fn require_signed_codex_bundle(
    phase: &str,
) -> Result<Option<SignedUsbAuthorization>, AppError> {
    signed_codex_authorization(phase, false)
}

pub(super) fn installed_launch_authorization() -> Result<Option<SignedUsbAuthorization>, AppError> {
    signed_codex_authorization("win-launch-target", true)
}

fn signed_usb_identity(
    phase: &str,
) -> Result<Option<(PathBuf, UsbFingerprint, UsbLicense, UsbLease)>, AppError> {
    signed_usb_identity_checked(phase, |_| Ok(()))
}

fn signed_usb_identity_checked(
    phase: &str,
    check_status: impl FnOnce(UsbGuardStatus) -> Result<(), AppError>,
) -> Result<Option<(PathBuf, UsbFingerprint, UsbLicense, UsbLease)>, AppError> {
    if crate::app::usb_revocation::has_pending_revocation() {
        return Err(engine(format!(
            "usb_revocation_persistence_pending phase={phase}：已验签作废状态尚未安全写入 U 盘和本机，Codex 操作保持锁定"
        )));
    }
    if !guard_required() {
        return Ok(None);
    }
    let (bundle, fingerprint, license, signed, lease) = authorized_bundle_license(check_status)
        .map_err(|error| engine(format!("usb_license_gate phase={phase} failed: {error}")))?;
    if signed && license.key_id.is_none() && signed_required() {
        return Err(engine(format!(
            "usb_license_missing_key_id phase={phase}：正式许可证必须包含 keyId"
        )));
    }
    if !signed {
        return Err(engine(format!(
            "usb_license_unsigned phase={phase}：未签名许可证只允许诊断和能力包操作，Codex 操作必须使用正式签名许可证"
        )));
    }
    if lease.installation_id.is_none() || lease.key_id.is_none() || lease.license_digest.is_none() {
        return Err(engine(format!(
            "usb_toctou_changed phase={phase}：当前租约缺少正式授权快照，请重启管理器"
        )));
    }

    let apps = bundle.join(USB_APPS_DIR_NAME);
    let codex_root = usb_codex_root(&bundle);
    for candidate in [&bundle, &apps, &codex_root] {
        if path_has_reparse_point(candidate)? {
            return Err(engine(format!(
                "usb_bundle_reparse phase={phase}：U 盘程序目录不能是 Junction/符号链接：{}",
                candidate.display()
            )));
        }
    }
    let _ = local_data_paths()
        .map_err(|error| engine(format!("usb_data_boundary phase={phase} failed: {error}")))?;
    Ok(Some((bundle, fingerprint, license, lease)))
}

/// A deferred file must belong to the live signed release before it is used.
pub(super) fn deferred_usb_digest(path: &Path, relative: &str) -> Result<Option<String>, AppError> {
    if !signed_required() || !guard_required() { return Ok(None); }
    let (root, fingerprint, _, _) = signed_usb_identity("deferred-component")?
        .ok_or_else(|| engine("使用组件需要有效 U 盘许可证"))?;
    if !codex_win_engine::same_windows_path(path, &root.join(relative)) {
        return Err(engine("组件不属于当前授权 U 盘"));
    }
    if fingerprint.anchor_schema != ANCHOR_SCHEMA_V3 { return Ok(None); }
    super::usb_bundle::deferred_input_digest(&root, relative, &fingerprint.anchor_sha256).map(Some)
}

pub(crate) fn authorize_live_usb_focus(root: &Path) -> Result<(), AppError> {
    let (bundle, _, _, _) =
        signed_usb_identity("win-focus-existing")?.ok_or_else(|| engine("当前 U 盘授权不可用"))?;
    if !codex_win_engine::same_windows_path(root, &usb_codex_root(&bundle)) {
        return Err(engine("当前会话不属于此 U 盘"));
    }
    Ok(())
}

fn signed_codex_authorization(
    phase: &str,
    installed_launch: bool,
) -> Result<Option<SignedUsbAuthorization>, AppError> {
    let Some((bundle, fingerprint, license, lease)) = signed_usb_identity(phase)? else {
        return Ok(None);
    };
    let direct_entry_required = if installed_launch && signed_required() && fingerprint.anchor_schema == ANCHOR_SCHEMA_V3 {
        crate::app::usb_bundle::verify_installed_launch(&bundle, &fingerprint.anchor_sha256)
    } else {
        verify_runtime_bundle_integrity(&bundle).and_then(|report| {
            if !report.anchor_sha256.eq_ignore_ascii_case(&fingerprint.anchor_sha256) {
                return Err(engine(format!("usb_bundle_anchor_changed phase={phase}：现场锚点与物理观察不一致")));
            }
            Ok(report.direct_entry_required)
        })
    }
    .map_err(|error| engine(format!("usb_bundle_invalid phase={phase}：{error}")))?;
    let codex_root = usb_codex_root(&bundle);
    Ok(Some(SignedUsbAuthorization {
        lease_id: Some(uuid::Uuid::parse_str(&lease.lease_id).map_err(|_| engine("当前 U 盘租约编号无效"))?),
        bundle_root: bundle.clone(),
        codex_root,
        fingerprint: fingerprint.clone(),
        direct_entry_required,
        installation_id: license.installation_id,
        key_id: license.key_id.unwrap_or_default(),
        license_digest: lease
            .license_digest
            .ok_or_else(|| engine("当前租约缺少许可证摘要"))?,
        checked_at_ms: now_ms(),
    }))
}

/// A narrowly scoped authorization for restoring the bundle's Codex payload
/// after a signed active state supersedes a verified revoked receipt. This
/// gate intentionally does not create a lease and never authorizes launch,
/// normal update, or general bundle mutation.
pub fn require_signed_codex_reinstall_bundle(
    phase: &str,
) -> Result<SignedUsbAuthorization, AppError> {
    match require_signed_codex_reinstall_bundle_deferred(phase)? {
        ReinstallGateOutcome::Authorized(authorization) => Ok(*authorization),
        ReinstallGateOutcome::DeferredCleanup(request) => (*request).cleanup_and_reject(),
    }
}

pub(crate) fn require_signed_codex_reinstall_bundle_deferred(
    phase: &str,
) -> Result<ReinstallGateOutcome, AppError> {
    if crate::app::usb_revocation::has_pending_revocation() {
        return Err(engine(format!(
            "usb_revocation_persistence_pending phase={phase}：作废状态尚未写入两处，不能安装或修复 Codex"
        )));
    }
    validate_signed_codex_reinstall_state(phase)
}

fn validate_signed_codex_reinstall_state(phase: &str) -> Result<ReinstallGateOutcome, AppError> {
    if !guard_required() {
        return Err(engine(format!(
            "usb_reinstall_not_usb phase={phase}: 当前不是受管 USB bundle"
        )));
    }
    let executable =
        std::env::current_exe().map_err(|error| engine(format!("无法确定安装器路径: {error}")))?;
    let bundle = bundle_root_for_executable(&executable)
        .ok_or_else(|| engine(format!("usb_reinstall_bundle_missing phase={phase}")))?;
    let observation = observe_windows_bundle(&bundle)?;
    let fingerprint = observation
        .fingerprint
        .clone()
        .ok_or_else(|| engine(format!("usb_reinstall_media_invalid phase={phase}")))?;
    let bundle_root = PathBuf::from(&observation.bundle_path);
    validate_bundle_policy_binding(&bundle_root)?;
    if crate::app::usb_revocation::policy(&bundle_root).map_err(engine)?
        != crate::app::usb_revocation::RegistrationPolicy::Required
    {
        return Err(engine(format!(
            "usb_reinstall_policy_invalid phase={phase}: 仅 schemaVersion=3 支持该恢复路径"
        )));
    }
    let license = read_license(&bundle_root)?
        .ok_or_else(|| engine(format!("usb_reinstall_license_missing phase={phase}")))?;
    if !validate_license(&license, &fingerprint).map_err(|error| {
        engine(format!(
            "usb_reinstall_license_invalid phase={phase}: {error}"
        ))
    })? {
        return Err(engine(format!(
            "usb_reinstall_unsigned phase={phase}: 恢复需要有效签名许可证"
        )));
    }
    let snapshot = crate::app::usb_revocation::local_snapshot(&bundle_root, &license, &fingerprint)
        .map_err(|error| {
            engine(format!(
                "usb_reinstall_state_invalid phase={phase}: {error}"
            ))
        })?;
    if !snapshot.had_verified_revoked_history {
        return Err(engine(format!(
            "usb_reinstall_no_revoked_history phase={phase}: 当前没有可验证的历史作废回执"
        )));
    }
    let recovery = crate::app::usb_bundle::verify_revocation_recovery_bundle(
        &bundle_root,
        &license,
        &fingerprint,
    )
    .map_err(|error| {
        engine(format!(
            "usb_reinstall_recovery_invalid phase={phase}: {error}"
        ))
    })?;
    if !recovery.payload_path.is_file()
        && fs::symlink_metadata(&recovery.payload_path)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(engine(format!(
            "usb_reinstall_payload_reparse phase={phase}: 缺失载荷路径被替换"
        )));
    }
    let _registration =
        crate::app::usb_revocation::load_registration(&bundle_root, &license, &fingerprint)
            .map_err(|error| {
                engine(format!(
                    "usb_reinstall_registration_invalid phase={phase}: {error}"
                ))
            })?;
    let decision = crate::app::usb_revocation::check_startup(&bundle_root, &license, &fingerprint)
        .map_err(|error| {
            engine(format!(
                "usb_reinstall_status_check_failed phase={phase}: {error}"
            ))
        })?;
    match decision {
        crate::app::usb_revocation::Decision::ActiveOnline { state_version }
        | crate::app::usb_revocation::Decision::ActiveOffline {
            state_version: Some(state_version),
        } if snapshot
            .highest_verified_revoked_version
            .is_some_and(|revoked| state_version > revoked) => {}
        crate::app::usb_revocation::Decision::Revoked { state_version } => {
            return Ok(ReinstallGateOutcome::DeferredCleanup(Box::new(
                DeferredRevocationCleanup {
                    observation,
                    bundle_root,
                    license,
                    fingerprint: fingerprint.clone(),
                    state_version,
                    conflict: false,
                    phase: phase.to_string(),
                },
            )));
        }
        crate::app::usb_revocation::Decision::StatusConflict { state_version } => {
            return Ok(ReinstallGateOutcome::DeferredCleanup(Box::new(
                DeferredRevocationCleanup {
                    observation,
                    bundle_root,
                    license,
                    fingerprint: fingerprint.clone(),
                    state_version,
                    conflict: true,
                    phase: phase.to_string(),
                },
            )));
        }
        _ => {
            return Err(engine(format!(
                "usb_reinstall_active_not_proven phase={phase}: 当前没有高于历史作废状态的有效 active 回执"
            )))
        }
    };
    let payload_missing = !recovery.payload_path.is_file();
    let runtime_missing = !bundle_root.join(USB_APPS_DIR_NAME).join("Codex").is_dir();
    if !payload_missing && !runtime_missing {
        return Err(engine(format!(
            "usb_reinstall_not_needed phase={phase}: 当前受管载荷已恢复"
        )));
    }
    let license_digest = license_digest(&bundle_root)?;
    Ok(ReinstallGateOutcome::Authorized(Box::new(SignedUsbAuthorization {
        lease_id: None,
        bundle_root: bundle_root.clone(),
        codex_root: usb_codex_root(&bundle_root),
        fingerprint: fingerprint.clone(),
        direct_entry_required: recovery.direct_entry_required,
        installation_id: license.installation_id,
        key_id: license.key_id.unwrap_or_default(),
        license_digest,
        checked_at_ms: now_ms(),
    })))
}

/// Re-authorize a pending reactivation updater transaction before it may
/// remove the exact staged MSIX it installed. This deliberately skips the
/// full bundle checksum pass because a crash can leave manifests and sums at
/// different commit phases; it still verifies the live removable-volume
/// fingerprint, signed license, registration, retained revoked history, and
/// a higher signed active status.
pub fn verify_signed_codex_reinstall_transaction(
    phase: &str,
    expected_bundle_root: &Path,
    expected_installation_id: &str,
    expected_fingerprint: &UsbFingerprint,
) -> Result<SignedUsbAuthorization, AppError> {
    if !guard_required() {
        return Err(engine(format!(
            "usb_reinstall_transaction_not_usb phase={phase}"
        )));
    }
    let executable =
        std::env::current_exe().map_err(|error| engine(format!("无法确定安装器路径: {error}")))?;
    let candidate = bundle_root_for_executable(&executable).ok_or_else(|| {
        engine(format!(
            "usb_reinstall_transaction_bundle_missing phase={phase}"
        ))
    })?;
    let observation = observe_windows_bundle(&candidate)?;
    if !observation.removable {
        return Err(engine(format!(
            "usb_reinstall_transaction_media_not_removable phase={phase}"
        )));
    }
    let fingerprint = observation.fingerprint.as_ref().ok_or_else(|| {
        engine(format!(
            "usb_reinstall_transaction_fingerprint_missing phase={phase}"
        ))
    })?;
    let bundle_root = PathBuf::from(&observation.bundle_path);
    let expected_root = fs::canonicalize(expected_bundle_root)
        .map_err(|error| engine(format!("解析事务授权根目录失败：{error}")))?;
    let observed_root = fs::canonicalize(&bundle_root)
        .map_err(|error| engine(format!("解析当前 USB 根目录失败：{error}")))?;
    if expected_root != observed_root
        || !license_core::fingerprints_match(fingerprint, expected_fingerprint)
    {
        return Err(engine(format!(
            "usb_reinstall_transaction_identity_changed phase={phase}"
        )));
    }
    validate_bundle_policy_binding(&bundle_root)?;
    if crate::app::usb_revocation::policy(&bundle_root).map_err(engine)?
        != crate::app::usb_revocation::RegistrationPolicy::Required
    {
        return Err(engine(format!(
            "usb_reinstall_transaction_policy_invalid phase={phase}"
        )));
    }
    let license = read_license(&bundle_root)?.ok_or_else(|| {
        engine(format!(
            "usb_reinstall_transaction_license_missing phase={phase}"
        ))
    })?;
    if license.installation_id != expected_installation_id
        || !validate_license(&license, fingerprint).map_err(|error| {
            engine(format!(
                "usb_reinstall_transaction_license_invalid phase={phase}: {error}"
            ))
        })?
    {
        return Err(engine(format!(
            "usb_reinstall_transaction_license_mismatch phase={phase}"
        )));
    }
    let direct_entry_required = crate::app::usb_bundle::direct_entry_policy_for_signed_anchor(
        &bundle_root,
        &fingerprint.anchor_sha256,
    )
    .map_err(|error| {
        engine(format!(
            "usb_reinstall_transaction_entry_policy_invalid phase={phase}: {error}"
        ))
    })?;
    if !direct_entry_required {
        return Err(engine(format!(
            "usb_reinstall_transaction_entry_policy_missing phase={phase}"
        )));
    }
    let snapshot = crate::app::usb_revocation::local_snapshot(&bundle_root, &license, fingerprint)
        .map_err(|error| {
            engine(format!(
                "usb_reinstall_transaction_state_invalid phase={phase}: {error}"
            ))
        })?;
    if !snapshot.had_verified_revoked_history
        || !snapshot.highest_verified_revoked_version.is_some()
    {
        return Err(engine(format!(
            "usb_reinstall_transaction_history_missing phase={phase}"
        )));
    }
    crate::app::usb_revocation::load_registration(&bundle_root, &license, fingerprint).map_err(
        |error| {
            engine(format!(
                "usb_reinstall_transaction_registration_invalid phase={phase}: {error}"
            ))
        },
    )?;
    let decision = crate::app::usb_revocation::check_startup(&bundle_root, &license, fingerprint)
        .map_err(|error| {
        engine(format!(
            "usb_reinstall_transaction_status_failed phase={phase}: {error}"
        ))
    })?;
    let active_version = match decision {
        crate::app::usb_revocation::Decision::ActiveOnline { state_version }
        | crate::app::usb_revocation::Decision::ActiveOffline {
            state_version: Some(state_version),
        } if snapshot
            .highest_verified_revoked_version
            .is_some_and(|revoked| state_version > revoked) =>
        {
            state_version
        }
        _ => {
            return Err(engine(format!(
                "usb_reinstall_transaction_not_active phase={phase}"
            )))
        }
    };
    log::debug!(
        "USB reactivation transaction authorized phase={phase} state_version={active_version} installation_id={expected_installation_id} anchor={}",
        fingerprint.anchor_sha256
    );
    Ok(SignedUsbAuthorization {
        lease_id: None,
        bundle_root: bundle_root.clone(),
        codex_root: usb_codex_root(&bundle_root),
        fingerprint: fingerprint.clone(),
        direct_entry_required,
        installation_id: license.installation_id,
        key_id: license.key_id.unwrap_or_default(),
        license_digest: license_digest(&bundle_root)?,
        checked_at_ms: now_ms(),
    })
}

/// The only shared install boundary that can accept either a normal live lease
/// or the narrowly validated reactivation reinstall state. All callers still
/// must identify the concrete USB install path after this check.
pub fn require_signed_codex_install_bundle(
    phase: &str,
) -> Result<Option<SignedUsbAuthorization>, AppError> {
    if !guard_required() {
        return Ok(None);
    }
    if let Ok(authorization) = require_signed_codex_bundle(phase) {
        return Ok(authorization);
    }
    require_signed_codex_reinstall_bundle(phase).map(Some)
}

/// Check whether the currently authorized USB install license carries the
/// 404token binding needed by first-install setup. This intentionally uses the
/// install authorization boundary, which also supports the narrowly scoped
/// signed reactivation reinstall path that has no live lease yet.
pub fn signed_install_account_binding_ready() -> Result<bool, AppError> {
    if !guard_required() {
        return Ok(true);
    }
    let authorization = require_signed_codex_install_bundle("install-account-binding")?
        .ok_or_else(|| engine("当前进程不是受管 USB bundle，不能检查签名账号绑定"))?;
    install_account_binding_ready_for(&authorization)
}

pub(crate) fn install_account_binding_ready_for(
    authorization: &SignedUsbAuthorization,
) -> Result<bool, AppError> {
    let bytes = fs::read(license_path(&authorization.bundle_root))
        .map_err(|error| engine(format!("读取当前 U 盘许可证失败：{error}")))?;
    let license = decode_usb_license(&bytes)?;
    if license.installation_id != authorization.installation_id
        || license_digest_from_bytes(&bytes) != authorization.license_digest
    {
        return Err(engine("usb_toctou_changed：安装授权后许可证已变化"));
    }
    let signed = validate_license(&license, &authorization.fingerprint)
        .map_err(|error| engine(format!("usb_license_invalid：{error}")))?;
    if !signed {
        return Err(engine(
            "usb_license_unsigned：自动导入账号需要有效的签名许可证",
        ));
    }
    let Some(binding) = license.account_binding.as_ref() else {
        return Ok(false);
    };
    license_core::validate_account_binding(binding)
        .map_err(|error| engine(format!("usb_account_binding_invalid：{error}")))?;
    Ok(binding.ccswitch.provider_id == "404token-sub2api"
        && !binding.ccswitch.device_api_key.trim().is_empty())
}

/// Re-observe and authorize the exact physical bundle owned by this manager
/// session.  Callers that hand work to a detached helper must persist this
/// fingerprint; a renderer path or a drive letter is not an authorization
/// token.
pub fn authorized_bundle_identity() -> Result<(PathBuf, UsbFingerprint), AppError> {
    authorized_bundle_license(|_| Ok(())).map(|(root, fingerprint, _, _, _)| (root, fingerprint))
}

fn authorized_bundle_license(
    check_status: impl FnOnce(UsbGuardStatus) -> Result<(), AppError>,
) -> Result<(PathBuf, UsbFingerprint, UsbLicense, bool, UsbLease), AppError> {
    let status = authorized_status().map_err(|error| engine(format!("usb_watchdog_not_ready：{error}")))?;
    check_status(status)?;
    let bundle_candidate =
        current_bundle_root().ok_or_else(|| engine("无法确定当前 U 盘套件目录"))?;
    // Re-observe the running bundle at the mutating boundary.  Do not trust
    // `status.json`'s renderer-oriented path snapshot: the watchdog may have
    // rediscovered the same volume using another valid Windows path spelling.
    let observation = observe_bundle(&bundle_candidate)?;
    let lease = read_lease().ok_or_else(|| engine("当前没有有效的 U 盘租约"))?;
    validate_lease_observation(&lease, &observation, std::process::id())?;
    let current_fingerprint = observation
        .fingerprint
        .as_ref()
        .ok_or_else(|| engine("当前安装器目录不在可移动 U 盘上"))?;
    let bundle = PathBuf::from(&observation.bundle_path);
    validate_bundle_policy_binding(&bundle)?;
    if path_has_reparse_point(&bundle)? {
        return Err(engine(format!(
            "当前 U 盘 bundle 根目录不能是 Junction/符号链接：{}",
            bundle.display()
        )));
    }
    let bytes = fs::read(license_path(&bundle))
        .map_err(|e| engine(format!("读取当前 U 盘许可证失败：{e}")))?;
    let license = decode_usb_license(&bytes)?;
    let signed = validate_license(&license, current_fingerprint)?;
    validate_lease_license_snapshot(&lease, &license, || Ok(license_digest_from_bytes(&bytes)))?;
    if !fingerprints_match(&license.fingerprint, &lease.fingerprint) {
        return Err(engine(format!(
            "当前许可证与本会话租约不一致（currentPath={} leasePath={}）",
            observation.bundle_path, lease.bundle_path
        )));
    }
    log::debug!(
        "USB install destination authorized by fingerprint current_path={} lease_path={} serial={} relative={} anchor_schema={} anchor={}",
        observation.bundle_path,
        lease.bundle_path,
        current_fingerprint.volume_serial,
        current_fingerprint.bundle_relative_path,
        current_fingerprint.anchor_schema,
        fingerprint_excerpt(&current_fingerprint.anchor_sha256)
    );
    Ok((bundle, current_fingerprint.clone(), license, signed, lease))
}

/// Live identity for metadata discovery. This type cannot authorize deployment.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UpdateCheckIdentity {
    pub bundle_root: PathBuf,
    pub fingerprint: UsbFingerprint,
    pub installation_id: String,
    pub license_digest: String,
}

impl From<SignedUsbAuthorization> for UpdateCheckIdentity {
    fn from(auth: SignedUsbAuthorization) -> Self {
        Self { bundle_root: auth.bundle_root, fingerprint: auth.fingerprint,
            installation_id: auth.installation_id, license_digest: auth.license_digest }
    }
}

pub(crate) fn update_check_identity() -> Result<UpdateCheckIdentity, AppError> {
    let (bundle_root, fingerprint, license, lease) = signed_usb_identity("codex-payload-check")?
        .ok_or_else(|| engine("当前进程不是 USB bundle，不能执行 USB payload 更新"))?;
    Ok(UpdateCheckIdentity { bundle_root, fingerprint, installation_id: license.installation_id,
        license_digest: lease.license_digest.ok_or_else(|| engine("当前租约缺少许可证摘要"))? })
}

/// Return the account binding from the currently authorized signed bundle.
/// The binding is consumed only by the backend launch hand-off and is never
/// returned to the renderer or written to local settings.
pub fn authorized_account_binding() -> Result<Option<license_core::UsbAccountBinding>, AppError> {
    if !guard_required() {
        return Ok(None);
    }
    let (_, _, license, signed, _) = authorized_bundle_license(|_| Ok(()))?;
    if license.signature.is_none() {
        return Ok(None);
    }
    if !signed {
        return Err(engine(
            "usb_license_unsigned：自动 CCSwitch 账号注入需要签名许可证",
        ));
    }
    let binding = license.account_binding;
    if let Some(binding) = binding.as_ref() {
        license_core::validate_account_binding(binding)
            .map_err(|error| engine(format!("usb_account_binding_invalid：{error}")))?;
    }
    Ok(binding)
}

#[cfg(windows)]
pub(super) fn claude_account() -> Result<(PathBuf, String, String), AppError> {
    let (root, _, license, lease) = signed_usb_identity_checked("claude-desktop", |status| {
        if status.codex_allowed { Ok(()) } else { Err(engine(status.codex_block_reason.unwrap_or(status.message))) }
    })?
        .ok_or_else(|| engine("Claude 需要当前 U 盘的签名账号"))?;
    let binding = license.account_binding.ok_or_else(|| engine("当前 U 盘未绑定 404token 账号"))?;
    license_core::validate_account_binding(&binding).map_err(|err| engine(err.to_string()))?;
    if binding.ccswitch.provider_id != "404token-sub2api" {
        return Err(engine("当前 U 盘没有可用的 404token 绑定"));
    }
    let identity = lease.license_digest.ok_or_else(|| engine("缺少账号绑定快照"))?;
    Ok((root, identity, binding.ccswitch.device_api_key))
}

/// Resolve and authorize the only install destination permitted to the fixed
/// USB product. Existing `apps`/`Codex` reparse points are rejected so a copied
/// or tampered bundle cannot redirect the payload onto C: or another volume.
pub fn authorized_usb_codex_root() -> Result<PathBuf, AppError> {
    let authorization = require_signed_codex_install_bundle("codex-install-destination")?
        .ok_or_else(|| engine("当前进程不是 USB bundle，不能解析 USB Codex 目录"))?;
    install_root_for(&authorization)
}

pub(crate) fn install_root_for(authorization: &SignedUsbAuthorization) -> Result<PathBuf, AppError> {
    let apps = authorization.bundle_root.join(USB_APPS_DIR_NAME);
    let codex = authorization.codex_root.clone();
    for candidate in [&apps, &codex] {
        if path_has_reparse_point(candidate)? {
            return Err(engine(format!(
                "U 盘程序目录不能是 Junction/符号链接：{}",
                candidate.display()
            )));
        }
    }
    Ok(codex)
}

fn validate_profile_path(name: &str, path: PathBuf) -> Result<PathBuf, AppError> {
    if path.as_os_str().is_empty() {
        return Err(engine(format!("Windows 用户环境缺少 {name}")));
    }
    if !path.is_absolute() {
        return Err(engine(format!("Windows 用户环境 {name} 不是绝对路径")));
    }
    Ok(path)
}

fn required_profile_path(name: &str) -> Result<PathBuf, AppError> {
    let value = std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| engine(format!("Windows 用户环境缺少 {name}")))?;
    validate_profile_path(name, PathBuf::from(value))
}

/// Validate that all mutable Codex state stays outside the removable product
/// volume. This is an observed boundary, not an AppX policy assumption.
pub fn local_data_paths() -> Result<UsbLocalDataPaths, AppError> {
    let desktop_profile_paths = codex_win_engine::desktop_user_profile_paths_if_elevated()
        .map_err(|error| {
            engine(format!(
                "无法读取当前桌面用户环境，不能解析 USB 配置目录：{error}"
            ))
        })?;
    local_data_paths_from_desktop_profile(desktop_profile_paths)
}

/// Resolve the USB data roots only when this process is both running in USB
/// mode and elevated. Deferred uninstall uses this to preserve its original
/// BaseDirs behavior for non-elevated and non-USB launches.
pub(crate) fn elevated_usb_local_data_paths() -> Result<Option<UsbLocalDataPaths>, AppError> {
    if !guard_required() {
        return Ok(None);
    }
    let desktop_profile_paths = codex_win_engine::desktop_user_profile_paths_if_elevated()
        .map_err(|error| {
            engine(format!(
                "无法读取当前桌面用户环境，不能解析 USB 卸载目录：{error}"
            ))
        })?;
    desktop_profile_paths
        .map(|paths| local_data_paths_from_desktop_profile(Some(paths)))
        .transpose()
}

fn local_data_paths_from_desktop_profile(
    desktop_profile_paths: Option<codex_win_engine::DesktopUserEnvironmentPaths>,
) -> Result<UsbLocalDataPaths, AppError> {
    let (roaming_app_data, local_app_data, user_profile, user_sid) = match desktop_profile_paths {
        Some(paths) => (
            validate_profile_path("APPDATA", paths.app_data)?,
            validate_profile_path("LOCALAPPDATA", paths.local_app_data)?,
            paths.user_profile,
            Some(paths.user_sid),
        ),
        None => (
            required_profile_path("APPDATA")?,
            required_profile_path("LOCALAPPDATA")?,
            std::env::var_os("USERPROFILE").map(PathBuf::from),
            None,
        ),
    };
    #[cfg(feature = "usb-cdp-diagnostic")]
    let codex_home = diagnostic_codex_home()?;
    #[cfg(not(feature = "usb-cdp-diagnostic"))]
    let codex_home = local_app_data
        .join("CodexAppManager")
        .join("usb-codex-home");
    let usb_root = current_bundle_volume_root()
        .and_then(|root| normalize_drive_root(&root.to_string_lossy()))
        .ok_or_else(|| engine("无法确定当前 U 盘卷，不能核验本地数据边界"))?;
    for (label, path) in [
        ("CODEX_HOME", &codex_home),
        ("APPDATA", &roaming_app_data),
        ("LOCALAPPDATA", &local_app_data),
    ] {
        let declared_root = normalize_drive_root(&path.to_string_lossy()).ok_or_else(|| {
            engine(format!(
                "{label} 不是本地 Windows 盘路径：{}",
                path.display()
            ))
        })?;
        let observed_root = observed_drive_root(path)?;
        if declared_root.eq_ignore_ascii_case(&usb_root)
            || observed_root.eq_ignore_ascii_case(&usb_root)
        {
            return Err(engine(format!(
                "{label} 当前声明或解析后指向产品 U 盘（{}，实际卷 {}），无法保证程序/数据分离",
                path.display(),
                observed_root
            )));
        }
    }
    Ok(UsbLocalDataPaths {
        codex_home,
        roaming_app_data,
        local_app_data,
        user_profile,
        user_sid,
    })
}

#[cfg(feature = "usb-cdp-diagnostic")]
const DIAGNOSTIC_CODEX_HOME_ENV: &str = "CODEX_USB_CDP_DIAGNOSTIC_CODEX_HOME";

#[cfg(feature = "usb-cdp-diagnostic")]
fn diagnostic_codex_home() -> Result<PathBuf, AppError> {
    let requested = std::env::var_os(DIAGNOSTIC_CODEX_HOME_ENV).map(PathBuf::from);
    validate_diagnostic_codex_home(requested)
}

#[cfg(feature = "usb-cdp-diagnostic")]
fn validate_diagnostic_codex_home(requested: Option<PathBuf>) -> Result<PathBuf, AppError> {
    let requested = requested.ok_or_else(|| engine(format!(
            "CDP 诊断启动前必须显式设置 {DIAGNOSTIC_CODEX_HOME_ENV} 为已有 Codex 配置目录；程序不会复制或新建配置"
        )))?;
    if !requested.is_absolute() {
        return Err(engine(format!(
            "{DIAGNOSTIC_CODEX_HOME_ENV} 必须是绝对路径"
        )));
    }
    let metadata = std::fs::symlink_metadata(&requested).map_err(|_| {
        engine(format!(
            "{DIAGNOSTIC_CODEX_HOME_ENV} 必须指向已存在的 Codex 配置目录"
        ))
    })?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(engine(format!(
            "{DIAGNOSTIC_CODEX_HOME_ENV} 必须指向普通目录，不能是文件或符号链接"
        )));
    }
    requested.canonicalize().map_err(|_| {
        engine(format!(
            "无法解析 {DIAGNOSTIC_CODEX_HOME_ENV} 指定的现有目录"
        ))
    })
}

/// Select the registry identity for user-scoped USB capability settings.
/// Elevated USB managers target the interactive desktop user's loaded hive;
/// non-elevated and non-USB callers retain the process user's HKCU behavior.
pub fn user_environment_registry_sid() -> Result<Option<String>, AppError> {
    if !guard_required() {
        return Ok(None);
    }
    codex_win_engine::desktop_user_profile_paths_if_elevated()
        .map(|paths| paths.map(|paths| paths.user_sid))
        .map_err(|error| {
            engine(format!(
                "无法读取当前桌面用户身份，不能选择 USB 环境变量配置：{error}"
            ))
        })
}

/// Re-check the physical USB identity at a privileged-operation boundary.
///
/// `require_authorized()` checks the status, lease and live helper lock for the
/// command boundary. A UAC prompt can remain open long enough for a user to
/// remove the drive, reassign its letter, or insert another removable disk.
/// Before a machine-level AppX-volume write we therefore resolve the current
/// lease fingerprint against the live removable volumes again and require the
/// requested root to be the same physical volume.  This keeps an elevated
/// helper from registering a different disk that happens to reuse the old
/// drive letter.
#[cfg(target_os = "windows")]
pub fn verify_authorized_volume_root(volume_root: &Path) -> Result<(), AppError> {
    let _ = require_signed_codex_bundle("appx-volume-boundary")?;
    let expected_root = normalize_drive_root(&volume_root.to_string_lossy())
        .ok_or_else(|| engine("AppX 目标卷不是本地盘根路径"))?;
    let status = current_status();
    if status.status != "authorized" || status.watchdog != "running" {
        return Err(engine(format!(
            "U 盘看门狗状态已变化（status={} watchdog={}），拒绝执行管理员卷操作",
            status.status, status.watchdog
        )));
    }
    let Some(lease) = read_lease() else {
        return Err(engine("当前没有有效的 U 盘租约，拒绝执行管理员卷操作"));
    };
    if lease.schema_version != LEASE_SCHEMA_VERSION || lease.product != PRODUCT_ID {
        return Err(engine("U 盘租约版本或产品标识不匹配，拒绝执行管理员卷操作"));
    }
    if lease.owner_pid != std::process::id() {
        return Err(engine("U 盘租约不属于当前安装器进程，拒绝执行管理员卷操作"));
    }
    let Some(observation) = scan_removable_for(&lease.fingerprint) else {
        return Err(engine("授权 U 盘在提权前未能重新验证，可能已拔出或被替换"));
    };
    let actual_root = observation
        .drive_root
        .as_deref()
        .and_then(normalize_drive_root)
        .ok_or_else(|| engine("无法确定已验证 U 盘的实际盘符"))?;
    if actual_root != expected_root {
        return Err(engine(format!(
            "U 盘盘符在提权前发生变化（请求 {expected_root}，当前 {actual_root}），请重新启动安装器"
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn verify_authorized_volume_root(_volume_root: &Path) -> Result<(), AppError> {
    Err(AppError::UnsupportedPlatform)
}

pub fn require_authorized() -> Result<(), AppError> {
    authorized_status().map(|_| ())
}

pub fn authorized_status() -> Result<UsbGuardStatus, AppError> {
    if !guard_required() {
        return Ok(disabled_status());
    }
    let deadline =
        std::time::Instant::now() + Duration::from_millis(AUTHORIZATION_RETRY_TIMEOUT_MS);
    loop {
        let status = stored_status();
        let lease_live = read_lease().is_some();
        #[cfg(target_os = "windows")]
        let helper_live = guard_helper_is_live();
        #[cfg(not(target_os = "windows"))]
        let helper_live = true;
        if status.status == "authorized"
            && status.watchdog == "running"
            && lease_live
            && helper_live
        {
            return Ok(status);
        }
        // Startup publishes the status and helper lock asynchronously. Only
        // wait for states that can legitimately settle; a mismatch/invalid
        // license must fail immediately and remain fail-closed.
        if !authorization_may_still_settle(&status) || std::time::Instant::now() >= deadline {
            return Err(engine(format!(
                "未检测到有效 U 盘租约或看门狗（status={} watchdog={} lease={} helper={}），拒绝执行受保护操作",
                status.status, status.watchdog, lease_live, helper_live
            )));
        }
        std::thread::sleep(Duration::from_millis(AUTHORIZATION_RETRY_INTERVAL_MS));
    }
}

fn authorization_may_still_settle(status: &UsbGuardStatus) -> bool {
    status.status == "starting" || (status.status == "authorized" && status.watchdog == "running")
}

fn mask_stale_authorized_status(
    mut status: UsbGuardStatus,
    lease_live: bool,
    helper_live: bool,
) -> UsbGuardStatus {
    if status.status == "authorized"
        && status.watchdog == "running"
        && (!lease_live || !helper_live)
    {
        status.status = "starting".to_string();
        status.watchdog = "not-running".to_string();
        status.codex_allowed = false;
        status.codex_block_reason = Some(format!(
            "usb_watchdog_not_ready：活动 U 盘租约或看门狗尚未就绪（lease={} helper={}）",
            lease_live, helper_live
        ));
        status.message = "U 盘授权正在准备中，请保持连接并稍后重试".to_string();
    }
    status
}

#[cfg(target_os = "windows")]
fn guard_helper_is_live() -> bool {
    lock_path().and_then(|path| {
        guard_lock_owner_is_live(&path, &local_guard_dir()?.join(GUARD_EXE_NAME))
    }).unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn wait_for_guard_helper_ready() -> bool {
    let deadline = std::time::Instant::now() + Duration::from_millis(GUARD_READY_TIMEOUT_MS);
    loop {
        if guard_helper_is_live() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(AUTHORIZATION_RETRY_INTERVAL_MS));
    }
}

/// Check local signed revocation metadata before the manager performs any
/// prerequisite or Codex recovery work. The returned boolean indicates that
/// the recovery validator has authorized the reduced, missing-payload layout;
/// callers still keep Codex blocked until `start_for_manager_inner` completes
/// the online decision.
fn local_revocation_preflight(
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
    license_is_signed: bool,
) -> Option<(String, bool)> {
    let policy = match crate::app::usb_revocation::policy(bundle) {
        Ok(policy) => policy,
        Err(error) => return Some((format!("USB 撤销策略无效：{error}"), false)),
    };
    if policy == crate::app::usb_revocation::RegistrationPolicy::LegacyUnenrolled {
        return None;
    }
    if !license_is_signed {
        return Some((
            "此 U 盘要求有效签名许可证和登记声明；当前许可证不能用于联网状态校验".to_string(),
            false,
        ));
    }
    let snapshot = match crate::app::usb_revocation::local_snapshot(bundle, license, fingerprint) {
        Ok(snapshot) => snapshot,
        Err(error) => return Some((format!("读取本地作废状态失败：{error}"), false)),
    };
    if snapshot.had_verified_revoked_history {
        let recovery =
            crate::app::usb_bundle::verify_revocation_recovery_bundle(bundle, license, fingerprint);
        let report = match recovery {
            Ok(report) => report,
            Err(error) => {
                return Some((
                    format!("发现历史作废记录，但当前 U 盘不满足受控恢复校验：{error}"),
                    false,
                ));
            }
        };
        match snapshot.decision {
            Some(crate::app::usb_revocation::Decision::Revoked { .. })
            | Some(crate::app::usb_revocation::Decision::StatusConflict { .. }) => {
                return Some((
                    "U 盘有已验证的作废回执，Codex 已锁定；正在核实最新状态".to_string(),
                    true,
                ));
            }
            Some(crate::app::usb_revocation::Decision::ActiveOffline { .. }) => {
                let payload_missing = !report.payload_path.is_file();
                let runtime_missing = !bundle.join(USB_APPS_DIR_NAME).join("Codex").is_dir();
                if payload_missing || runtime_missing {
                    return Some((
                        "U 盘收到恢复所需的本地状态，但 Codex 安装载荷不完整；联网复核后只允许重新安装".to_string(),
                        true,
                    ));
                }
            }
            _ => {}
        }
    } else if let Err(error) =
        crate::app::usb_revocation::load_registration(bundle, license, fingerprint)
    {
        return Some((
            format!("缺少或无法验证登记声明，需修复后才能联网校验：{error}"),
            false,
        ));
    }
    None
}

/// Passed once from preflight to the startup worker, never persisted or shared across opens.
pub(crate) struct PreflightLicense(UsbLicense);

impl PreflightLicense {
    fn matches(&self, current: &UsbLicense, observed: &UsbFingerprint) -> bool {
        self.0 == *current && license_core::fingerprints_match(&self.0.fingerprint, observed)
    }
}

fn startup_preflight_impl(complete_integrity: bool, proof: &mut Option<PreflightLicense>) -> Result<StartupPreflight, AppError> {
    if !guard_required() {
        set_startup_integrity_pending(false);
        return Ok(StartupPreflight::Ready);
    }
    set_startup_integrity_pending(!complete_integrity);
    let bundle = current_bundle_root()
        .ok_or_else(|| engine("usb_license_bundle_missing：无法确定当前 USB bundle"))?;
    validate_bundle_policy_binding(&bundle)?;
    let observation = observe_bundle(&bundle)?;
    let fingerprint = observation
        .fingerprint
        .as_ref()
        .ok_or_else(|| engine("usb_license_media_invalid：当前介质必须是可移动 NTFS U 盘"))?;
    let license = match read_license(&bundle) {
        Err(error) => Err(format!(
            "usb_license_invalid：启动前许可证读取失败：{error}"
        )),
        Ok(Some(license)) => match validate_current_license(&license, fingerprint, proof.as_ref()) {
            Err(error) => Err(format!(
                "usb_license_invalid：启动前许可证校验失败：{error}"
            )),
            Ok(false) if signed_required() => {
                Err("usb_license_unsigned：SignedRequired 启动前拒绝未签名许可证".to_string())
            }
            Ok(_) if signed_required() && license.key_id.is_none() => Err(
                "usb_license_missing_key_id：SignedRequired 启动前拒绝缺少 keyId 的许可证"
                    .to_string(),
            ),
            Ok(signed) => Ok(Some((license, signed))),
        },
        Ok(None) if signed_required() => {
            Err("usb_license_missing：SignedRequired 启动前缺少 usb-license.json".to_string())
        }
        Ok(None) => Ok(None),
    };
    let (license_reason, revocation_restriction) = match license {
        Ok(Some((license, signed))) => {
            if !super::usb_manager_update::matches_base(&bundle, &fingerprint.anchor_sha256, &license.installation_id) {
                return Err(engine("更新管理器与本盘授权不匹配"));
            }
            let restriction = local_revocation_preflight(&bundle, &license, fingerprint, signed);
            *proof = (signed && signed_required()).then_some(PreflightLicense(license));
            (None, restriction)
        }
        Ok(None) => (None, None),
        Err(reason) => (Some(reason), None),
    };
    let recovery_layout_validated = revocation_restriction
        .as_ref()
        .is_some_and(|(_, recovery_validated)| *recovery_validated);
    if complete_integrity && !recovery_layout_validated {
        verify_runtime_bundle_integrity(&bundle).map_err(|error| {
            engine(format!(
                "usb_bundle_invalid：启动前完整 bundle 校验失败：{error}"
            ))
        })?;
    }
    let _ = local_data_paths()?;
    if let Some((reason, _)) = revocation_restriction {
        set_startup_integrity_pending(true);
        return Ok(StartupPreflight::RevocationPending { reason });
    }
    if complete_integrity {
        set_startup_integrity_pending(false);
        Ok(match license_reason {
            Some(reason) => StartupPreflight::AuthorizationBlocked { reason },
            None => StartupPreflight::Ready,
        })
    } else {
        Ok(StartupPreflight::IntegrityPending {
            reason: license_reason.unwrap_or_else(|| {
                "启动完整性校验将在本地界面显示后完成；校验期间不开放 Codex 操作".to_string()
            }),
        })
    }
}

/// Validate the medium before the local shell opens. The worker establishes the lease.
pub(crate) fn startup_preflight(proof: &mut Option<PreflightLicense>) -> Result<StartupPreflight, AppError> {
    startup_preflight_impl(false, proof)
}

/// Complete the preflight synchronously for machines that need a bundled
/// runtime installed before a Tauri window can be created. This preserves the
/// old fail-closed prerequisite path while the normal path gets a visible
/// local shell first.
pub(crate) fn complete_startup_preflight(proof: &mut Option<PreflightLicense>) -> Result<StartupPreflight, AppError> {
    startup_preflight_impl(true, proof)
}

fn validate_current_license(license: &UsbLicense, physical: &UsbFingerprint, proof: Option<&PreflightLicense>) -> Result<bool, AppError> {
    if proof.is_some_and(|prior| prior.matches(license, physical)) { return Ok(true); }
    validate_license(license, physical)
}

pub fn startup_integrity_pending() -> bool {
    matches!(*STARTUP_INTEGRITY.lock().unwrap_or_else(|error| error.into_inner()), StartupIntegrity::Pending)
}

pub fn write_status(status: &UsbGuardStatus) -> Result<(), AppError> {
    if SUPPRESS_STATUS_AFTER_UNINSTALL.load(Ordering::SeqCst) {
        return Ok(());
    }
    write_json_atomic(&status_path()?, status)
}

fn write_lease(lease: &UsbLease) -> Result<(), AppError> {
    write_json_atomic(&lease_path()?, lease)
}

fn read_lease() -> Option<UsbLease> {
    lease_path().ok().and_then(|path| read_json(&path))
}

fn remove_lease() {
    if let Ok(path) = lease_path() {
        let backup = atomic_file::backup_path(&path);
        let _ = fs::remove_file(&path);
        // atomic_file keeps a recovery backup.  Leaving it behind would make
        // the headless helper resurrect a supposedly stopped lease.
        let _ = fs::remove_file(backup);
    }
}

pub fn register_process(
    pid: u32,
    role: impl Into<String>,
    executable: Option<&Path>,
) -> Result<(), AppError> {
    let role = role.into();
    let Some(mut lease) = read_lease() else {
        return Ok(());
    };
    if lease.owner_pid != std::process::id() && lease.owner_pid != pid {
        // A stale manager must not append to a newer session's lease.
        return Ok(());
    }
    if let Some(existing) = lease
        .managed_processes
        .iter_mut()
        .find(|item| item.pid == pid)
    {
        existing.role = role.clone();
        existing.executable = executable.map(|path| path.to_string_lossy().into_owned());
        return write_lease(&lease);
    }
    lease.managed_processes.push(ManagedProcess {
        pid,
        role,
        executable: executable.map(|path| path.to_string_lossy().into_owned()),
        started_at_ms: now_ms(),
    });
    write_lease(&lease)
}

fn executable_name(path: &str) -> Option<String> {
    path.rsplit(['/', '\\'])
        .next()
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
}

#[cfg(target_os = "windows")]
fn tasklist_pids(image_name: &str) -> Vec<u32> {
    let output = Command::new("tasklist")
        .args([
            "/FI",
            &format!("IMAGENAME eq {image_name}"),
            "/FO",
            "CSV",
            "/NH",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter_map(|line| {
            let fields = line
                .split("\",\"")
                .map(|part| part.trim_matches('"'))
                .collect::<Vec<_>>();
            fields.get(1)?.replace(',', "").parse::<u32>().ok()
        })
        .collect()
}

#[cfg(not(target_os = "windows"))]
fn tasklist_pids(_image_name: &str) -> Vec<u32> {
    Vec::new()
}

pub fn snapshot_processes(image_name: &str) -> Vec<u32> {
    tasklist_pids(image_name)
}

/// Register processes that appeared after a manager-owned launch.  The
/// before/after PID comparison avoids claiming a user's pre-existing Codex
/// process, while the stored image marker gives taskkill a second scope check.
pub fn register_new_processes(before: &[u32], image_name: &str, role: &str) {
    let executable = Path::new(image_name);
    for pid in snapshot_processes(image_name) {
        if before.contains(&pid) {
            continue;
        }
        if let Err(error) = register_process(pid, role.to_string(), Some(executable)) {
            log::warn!("USB guard could not register pid={pid} role={role}: {error}");
        }
    }
}

pub fn register_new_codex_processes(before_codex: &[u32], before_chatgpt: &[u32]) {
    if guard_required() {
        let Some(codex_root) = current_usb_codex_root().and_then(|root| root.canonicalize().ok())
        else {
            log::warn!(
                "USB guard could not resolve the current Codex root for process registration"
            );
            return;
        };
        register_new_usb_codex_processes(before_codex, &codex_root);
        return;
    }
    register_new_processes(before_codex, "Codex.exe", "codex");
    register_new_processes(before_chatgpt, "ChatGPT.exe", "codex");
}

#[cfg(target_os = "windows")]
fn register_new_usb_codex_processes(before: &[u32], codex_root: &Path) {
    let Some(expected_entry) = usb_codex_entry_executable(codex_root) else {
        log::warn!(
            "USB guard could not resolve the manager-launchable Codex executable under {}",
            codex_root.display()
        );
        return;
    };
    let Some(image_name) = expected_entry.file_name().and_then(|name| name.to_str()) else {
        log::warn!("USB guard Codex manifest entry has a non-UTF-8 filename");
        return;
    };
    let pids = match snapshot_usb_process_names(&[image_name]) {
        Ok(pids) => pids,
        Err(error) => { log::warn!("USB guard process registration: {error}"); return; }
    };
    for pid in pids {
        if before.contains(&pid) {
            continue;
        }
        let image = match process_image_path(pid) {
            Ok(image) => image,
            Err(error) => {
                log::warn!("USB guard could not query Codex entry image pid={pid}: {error}");
                continue;
            }
        };
        if !codex_win_engine::same_windows_path(&expected_entry, &image) {
            continue;
        }
        if let Err(error) = register_process(pid, "codex", Some(&image)) {
            log::warn!("USB guard could not register Codex entry pid={pid}: {error}");
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn register_new_usb_codex_processes(_before: &[u32], _codex_root: &Path) {}

/// Capture the pre-launch exclusion set in one Windows snapshot.
pub fn snapshot_usb_codex_entry_processes() -> Result<Vec<u32>, AppError> {
    let legacy =
        current_usb_codex_root().and_then(|root| codex_win_engine::installed_app_exe(&root));
    let mut names = vec!["Codex.exe", "CodexCore.dat"];
    if let Some(name) = legacy
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|v| v.to_str())
    {
        names.push(name);
    }
    snapshot_usb_process_names(&names)
}

#[cfg(windows)]
fn snapshot_usb_process_names(names: &[&str]) -> Result<Vec<u32>, AppError> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(engine(format!(
            "读取进程快照失败：{}",
            io::Error::last_os_error()
        )));
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut pids = Vec::new();
    let mut first = true;
    loop {
        let found = unsafe {
            if first {
                Process32FirstW(snapshot.as_raw_handle(), &mut entry)
            } else {
                Process32NextW(snapshot.as_raw_handle(), &mut entry)
            }
        };
        if found == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(pids)
            } else {
                Err(engine(format!("进程快照不完整：{error}")))
            };
        }
        first = false;
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let image = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if names.iter().any(|name| image.eq_ignore_ascii_case(name)) {
            pids.push(entry.th32ProcessID);
        }
    }
}

#[cfg(not(windows))]
fn snapshot_usb_process_names(_names: &[&str]) -> Result<Vec<u32>, AppError> { Ok(Vec::new()) }

fn usb_codex_entry_executable(codex_root: &Path) -> Option<PathBuf> {
    let canonical_root = fs::canonicalize(codex_root).ok()?;
    let executable =
        fs::canonicalize(
            codex_win_engine::installed_codex_launch_exe_for_usb_mode(&canonical_root).ok()?,
        )
        .ok()?;
    if !executable.is_file()
        || !executable
            .parent()
            .is_some_and(|parent| codex_win_engine::same_windows_path(parent, &canonical_root))
    {
        return None;
    }
    Some(executable)
}

/// Close only this Bundle's manifest-declared Codex entry processes before
/// revocation cleanup. Each candidate is reopened once and its image path is
/// checked on the same process handle that receives WM_CLOSE/TerminateProcess.
/// The caller must still run the strict `apps/Codex` process probe before any
/// file deletion; unknown or unqueryable live processes therefore fail closed.
pub(crate) fn close_codex_entry_processes_for_revocation(
    bundle_root: &Path,
) -> Result<(), AppError> {
    #[cfg(target_os = "windows")]
    {
        let canonical_bundle = fs::canonicalize(bundle_root)
            .map_err(|error| engine(format!("无法确认 USB Bundle 路径：{error}")))?;
        let codex_root = canonical_bundle
            .join(USB_APPS_DIR_NAME)
            .join(USB_CODEX_DIR_NAME);
        let canonical_codex_root = fs::canonicalize(&codex_root)
            .map_err(|error| engine(format!("无法确认 apps/Codex 路径：{error}")))?;
        if !codex_win_engine::same_windows_path(&codex_root, &canonical_codex_root) {
            return Err(engine("apps/Codex 路径发生重解析变化，拒绝关闭进程"));
        }
        let expected = usb_codex_entry_executable(&canonical_codex_root)
            .ok_or_else(|| engine("无法从 AppxManifest.xml 确认 Codex 官方入口，拒绝猜测进程名"))?;
        let image_name = expected
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| engine("AppxManifest.xml 中的 Codex 入口名称无效"))?;
        for pid in snapshot_processes(image_name) {
            let managed = ManagedProcess {
                pid,
                role: "codex".to_string(),
                executable: Some(expected.to_string_lossy().into_owned()),
                started_at_ms: now_ms(),
            };
            // A same-name executable outside this Bundle is intentionally
            // ignored. The strict post-close probe catches a live target whose
            // image could not be queried or whose close did not complete.
            let _ = terminate_usb_codex_process_under_root(&canonical_codex_root, &managed);
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = bundle_root;
        Err(engine("仅支持在 Windows 上安全核验 USB Codex 进程"))
    }
}

fn codex_image_is_owned_by_root(codex_root: &Path, registered: &Path, actual: &Path) -> bool {
    let Some(expected) = usb_codex_entry_executable(codex_root) else {
        return false;
    };
    codex_win_engine::same_windows_path(registered, &expected)
        && codex_win_engine::same_windows_path(actual, &expected)
}

#[cfg(target_os = "windows")]
pub(super) fn process_image_path(pid: u32) -> io::Result<PathBuf> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW};

    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::from_raw_os_error(
            unsafe { GetLastError() } as i32
        ));
    }
    let mut buffer = vec![0_u16; 32_768];
    let mut length = buffer.len() as u32;
    let queried =
        unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut length) };
    let error = if queried == 0 {
        Some(io::Error::from_raw_os_error(
            unsafe { GetLastError() } as i32
        ))
    } else {
        None
    };
    unsafe { CloseHandle(process) };
    if let Some(error) = error {
        return Err(error);
    }
    use std::os::windows::ffi::OsStringExt;
    Ok(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..length as usize],
    )))
}

#[cfg(not(target_os = "windows"))]
fn process_image_path(_pid: u32) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process image queries are only available on Windows",
    ))
}

/// Return the PIDs registered by the current lease for a role.  Consumers use
/// this instead of discovering every process with the same image name.
pub fn managed_processes_for_role(role: &str) -> Vec<ManagedProcess> {
    read_lease()
        .map(|lease| {
            lease
                .managed_processes
                .into_iter()
                .filter(|process| process.role == role)
                .collect()
        })
        .unwrap_or_default()
}

/// Terminate only the processes for one lease role. This is shared by the
/// watchdog expiry path and the CCSwitch uninstall path.
pub fn terminate_managed_processes_for_role(role: &str) -> usize {
    let Some(lease) = read_lease() else {
        return 0;
    };
    let mut scoped = lease;
    scoped
        .managed_processes
        .retain(|process| process.role == role);
    terminate_managed_processes(&scoped)
}

#[cfg(target_os = "windows")]
fn process_matches(pid: u32, expected_image: Option<&str>) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(output) = output else { return false };
    let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    if !text.contains(&format!("\"{pid}\"")) {
        return false;
    }
    expected_image
        .map(|name| text.contains(&format!("\"{}\"", name.to_ascii_lowercase())))
        .unwrap_or(true)
}

#[cfg(not(target_os = "windows"))]
fn process_matches(_pid: u32, _expected_image: Option<&str>) -> bool {
    false
}

#[cfg(target_os = "windows")]
fn terminate_managed_processes(lease: &UsbLease) -> usize {
    terminate_managed_processes_with_verified_codex(lease, &[])
}

#[cfg(target_os = "windows")]
fn terminate_managed_processes_with_verified_codex(
    lease: &UsbLease,
    verified_codex: &[(ManagedProcess, OwnedProcessHandle)],
) -> usize {
    let mut terminated = 0;
    let self_pid = std::process::id();
    for managed in &lease.managed_processes {
        if managed.pid == self_pid {
            continue;
        }
        if managed.role == "codex" {
            let stopped = match verified_codex.iter().find(|(entry, _)| entry == managed) {
                Some((_, process)) => terminate_verified_usb_codex_process(process, managed.pid),
                None => terminate_usb_codex_process(lease, managed),
            };
            if stopped {
                terminated += 1;
            }
            continue;
        }
        let expected_image = managed
            .executable
            .as_deref()
            .and_then(executable_name)
            .map(|value| value.to_ascii_lowercase());
        if !process_matches(managed.pid, expected_image.as_deref()) {
            continue;
        }
        // Non-Codex helpers retain their existing PID/name based behavior.
        // USB Codex uses a different path below: its manifest-entry image
        // validation and termination share one process handle to avoid PID reuse.
        let pid_text = managed.pid.to_string();
        // The watchdog is itself a child of the manager.
        let mut close = Command::new("taskkill");
        close.args(["/PID", &pid_text]).creation_flags(CREATE_NO_WINDOW);
        if managed.role != "manager" { close.arg("/T"); }
        let graceful = close.output();
        if graceful.as_ref().is_err() || !graceful.as_ref().is_ok_and(|out| out.status.success()) {
            log::debug!(
                "USB guard graceful close did not complete pid={} role={}",
                managed.pid,
                managed.role
            );
        }
        std::thread::sleep(Duration::from_millis(250));
        if !process_matches(managed.pid, expected_image.as_deref()) {
            terminated += 1;
            continue;
        }
        match close.arg("/F").output()
        {
            Ok(output) if output.status.success() => terminated += 1,
            Ok(output) => log::warn!(
                "USB guard could not terminate pid={} role={} error={}",
                managed.pid,
                managed.role,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => log::warn!(
                "USB guard taskkill failed pid={} role={} error={error}",
                managed.pid,
                managed.role
            ),
        }
    }
    terminated
}

#[cfg(target_os = "windows")]
struct OwnedProcessHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(target_os = "windows")]
impl Drop for OwnedProcessHandle {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(target_os = "windows")]
fn terminate_usb_codex_process(lease: &UsbLease, managed: &ManagedProcess) -> bool {
    let codex_root = PathBuf::from(&lease.bundle_path)
        .join(USB_APPS_DIR_NAME)
        .join(USB_CODEX_DIR_NAME);
    terminate_usb_codex_process_under_root(&codex_root, managed)
}

#[cfg(target_os = "windows")]
fn terminate_usb_codex_process_under_root(codex_root: &Path, managed: &ManagedProcess) -> bool {
    open_verified_usb_codex_process_under_root(codex_root, managed)
        .is_some_and(|process| terminate_verified_usb_codex_process(&process, managed.pid))
}

#[cfg(target_os = "windows")]
fn terminate_verified_usb_codex_process(process: &OwnedProcessHandle, pid: u32) -> bool {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

    if unsafe { WaitForSingleObject(process.0, 0) } != windows_sys::Win32::Foundation::WAIT_TIMEOUT {
        return false;
    }
    request_graceful_close_to_verified_process(process.0, pid);
    match unsafe { WaitForSingleObject(process.0, 250) } {
        WAIT_OBJECT_0 => return true,
        windows_sys::Win32::Foundation::WAIT_TIMEOUT => {}
        status => {
            log::warn!(
                "USB guard could not wait for verified USB Codex entry pid={pid} status={status}"
            );
            return false;
        }
    }
    if unsafe { TerminateProcess(process.0, 1) } == 0 {
        log::warn!(
            "USB guard could not terminate verified USB Codex entry pid={pid} error={}",
            unsafe { windows_sys::Win32::Foundation::GetLastError() }
        );
        return false;
    }
    (unsafe { WaitForSingleObject(process.0, 5_000) }) == WAIT_OBJECT_0
}

#[cfg(target_os = "windows")]
struct VerifiedCloseContext {
    pid: u32,
    process: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn post_close_to_verified_process(
    hwnd: windows_sys::Win32::Foundation::HWND,
    context: windows_sys::Win32::Foundation::LPARAM,
) -> i32 {
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    let context = unsafe { &*(context as *const VerifiedCloseContext) };
    if unsafe { WaitForSingleObject(context.process, 0) } != WAIT_TIMEOUT {
        return 0;
    }
    let mut window_pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut window_pid) };
    if window_pid == context.pid {
        // WM_CLOSE is a graceful request to windows owned by the already
        // verified process. It does not target or terminate child processes.
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    }
    1
}

#[cfg(target_os = "windows")]
fn request_graceful_close_to_verified_process(
    process: windows_sys::Win32::Foundation::HANDLE,
    pid: u32,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;
    let context = VerifiedCloseContext { pid, process };
    unsafe {
        EnumWindows(
            Some(post_close_to_verified_process),
            &context as *const VerifiedCloseContext as isize,
        );
    }
}

#[cfg(target_os = "windows")]
fn open_verified_usb_codex_process_under_root(
    codex_root: &Path,
    managed: &ManagedProcess,
) -> Option<OwnedProcessHandle> {
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    };

    if managed.role != "codex" {
        return None;
    }
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            0,
            managed.pid,
        )
    };
    if raw.is_null() {
        return None;
    }
    let process = OwnedProcessHandle(raw);
    if unsafe { WaitForSingleObject(process.0, 0) } != WAIT_TIMEOUT {
        return None;
    }

    let mut buffer = vec![0_u16; 32_768];
    let mut length = buffer.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process.0, 0, buffer.as_mut_ptr(), &mut length) } == 0 {
        return None;
    }
    use std::os::windows::ffi::OsStringExt;
    let image = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length as usize]));
    let canonical_codex_root = fs::canonicalize(codex_root).ok()?;
    if !codex_win_engine::same_windows_path(codex_root, &canonical_codex_root) {
        return None;
    }
    let registered = fs::canonicalize(managed.executable.as_deref().map(Path::new)?).ok()?;
    let image = fs::canonicalize(image).ok()?;
    if !codex_image_is_owned_by_root(&canonical_codex_root, &registered, &image) {
        return None;
    }
    // Recheck liveness using the same object that TerminateProcess will
    // receive. A PID reused after this point cannot redirect the operation.
    if unsafe { WaitForSingleObject(process.0, 0) } != WAIT_TIMEOUT {
        return None;
    }
    Some(process)
}

#[cfg(target_os = "windows")]
fn retain_verified_usb_codex_processes(
    bundle: &Path,
    managed_processes: &[ManagedProcess],
    verified: &mut Vec<(ManagedProcess, OwnedProcessHandle)>,
) {
    verified.retain(|(entry, _)| managed_processes.contains(entry));
    let codex_root = bundle.join(USB_APPS_DIR_NAME).join(USB_CODEX_DIR_NAME);
    for entry in managed_processes.iter().filter(|entry| entry.role == "codex") {
        if !verified.iter().any(|(managed, _)| managed == entry) {
            if let Some(handle) = open_verified_usb_codex_process_under_root(&codex_root, entry) {
                verified.push((entry.clone(), handle));
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn terminate_managed_processes(_lease: &UsbLease) -> usize {
    0
}

#[cfg(target_os = "windows")]
fn wide(value: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(target_os = "windows")]
fn observe_windows_bundle(bundle_root: &Path) -> Result<UsbObservation, AppError> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOVABLE;

    // `canonicalize` resolves 8.3 spellings and directory reparse points;
    // `normalize_bundle_path` then converts the verbatim result (`\\?\D:\...`)
    // to one stable DOS form for status/log output. Authorization itself still
    // uses the fingerprint below, never this string.
    let resolved = fs::canonicalize(bundle_root).map_err(|error| {
        engine(format!(
            "无法解析 U 盘套件真实路径 {}: {error}",
            bundle_root.display()
        ))
    })?;
    let path = normalize_bundle_path(&resolved.to_string_lossy()).ok_or_else(|| {
        engine(format!(
            "U 盘套件解析后不是本地 Windows 绝对路径: {}",
            resolved.display()
        ))
    })?;
    let normalized_bundle_root = PathBuf::from(&path);
    let drive_root = normalize_drive_root(&path)
        .ok_or_else(|| engine(format!("无法从路径识别 Windows 卷: {path}")))?;
    let root_wide = wide(&drive_root);
    let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
    if drive_type != DRIVE_REMOVABLE {
        return Ok(UsbObservation {
            removable: false,
            drive_root: Some(drive_root),
            bundle_path: path,
            fingerprint: None,
        });
    }

    let mut serial = 0_u32;
    let mut max_component = 0_u32;
    let mut flags = 0_u32;
    let mut volume_name = [0_u16; 256];
    let mut fs_name = [0_u16; 256];
    let ok = unsafe {
        GetVolumeInformationW(
            root_wide.as_ptr(),
            volume_name.as_mut_ptr(),
            volume_name.len() as u32,
            &mut serial,
            &mut max_component,
            &mut flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(engine(format!(
            "读取 U 盘卷序列号失败: {}",
            io::Error::last_os_error()
        )));
    }
    let fs_name_len = fs_name
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(fs_name.len());
    let file_system = String::from_utf16_lossy(&fs_name[..fs_name_len]);
    if !file_system.eq_ignore_ascii_case("NTFS") {
        // A removable FAT/exFAT volume is visible but is not an authorized
        // release medium. Returning no fingerprint makes every lease and
        // signed operation fail closed without treating a different
        // filesystem as an equivalent USB identity.
        return Ok(UsbObservation {
            removable: true,
            drive_root: Some(drive_root),
            bundle_path: path,
            fingerprint: None,
        });
    }
    let relative =
        bundle_relative_path(&path, &drive_root).ok_or_else(|| engine("U 盘目录不在卷根路径下"))?;
    let anchor_schema = bundle_anchor_schema(&normalized_bundle_root)?;
    let fingerprint = UsbFingerprint {
        volume_serial: serial,
        anchor_sha256: anchor_sha256(&normalized_bundle_root)?,
        bundle_relative_path: relative,
        anchor_schema,
    };
    Ok(UsbObservation {
        removable: true,
        drive_root: Some(drive_root),
        bundle_path: path,
        fingerprint: Some(fingerprint),
    })
}

#[cfg(not(target_os = "windows"))]
fn observe_windows_bundle(_bundle_root: &Path) -> Result<UsbObservation, AppError> {
    Err(AppError::UnsupportedPlatform)
}

pub fn observe_bundle(bundle_root: &Path) -> Result<UsbObservation, AppError> {
    observe_windows_bundle(bundle_root)
}

#[cfg(target_os = "windows")]
fn scan_removable_with_error(
    expected: &UsbFingerprint,
    last_drive: Option<&str>,
) -> Result<Option<UsbObservation>, AppError> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};

    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(engine(format!("无法枚举 Windows 卷: {}", io::Error::last_os_error())));
    }
    scan_mounted_removable(
        drives,
        expected,
        last_drive,
        |root| unsafe { GetDriveTypeW(wide(root).as_ptr()) },
        observe_windows_bundle,
    )
}

#[cfg(target_os = "windows")]
fn scan_mounted_removable(
    drives: u32,
    expected: &UsbFingerprint,
    last_drive: Option<&str>,
    drive_type: impl Fn(&str) -> u32,
    observe: impl Fn(&Path) -> Result<UsbObservation, AppError>,
) -> Result<Option<UsbObservation>, AppError> {
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_NO_ROOT_DIR, DRIVE_REMOVABLE, DRIVE_UNKNOWN,
    };

    let mut matched = None;
    let mut last_drive_error = None;
    for letter in b'A'..=b'Z' {
        if drives & (1_u32 << (letter - b'A')) == 0 {
            continue;
        }
        let root = format!("{}:\\", letter as char);
        let previously_matched = last_drive == Some(root.as_str());
        let kind = drive_type(&root);
        if kind != DRIVE_REMOVABLE {
            // A known drive letter is assigned, but its volume may still be
            // remounting. Keep that observation distinct from a missing drive.
            if previously_matched && matches!(kind, DRIVE_UNKNOWN | DRIVE_NO_ROOT_DIR) {
                last_drive_error = Some(engine(format!("授权 U 盘盘符 {root} 暂时无法访问")));
            }
            continue;
        }
        let Some(candidate) = bundle_path_on_drive(&root, &expected.bundle_relative_path) else {
            continue;
        };
        match observe(Path::new(&candidate)) {
            Ok(observation)
                if observation
                    .fingerprint
                    .as_ref()
                    .is_some_and(|actual| fingerprints_match(expected, actual)) =>
            {
                if matched.replace(observation).is_some() {
                    return Err(engine("同时找到多个匹配的 U 盘，无法确认唯一授权设备"));
                }
            }
            Err(error) if previously_matched => last_drive_error = Some(error),
            _ => {}
        }
    }
    match (matched, last_drive_error) {
        (None, Some(error)) => Err(error),
        (matched, _) => Ok(matched),
    }
}

#[cfg(target_os = "windows")]
fn scan_removable_for(expected: &UsbFingerprint) -> Option<UsbObservation> {
    scan_removable_with_error(expected, None).ok().flatten()
}

#[cfg(not(target_os = "windows"))]
fn scan_removable_for(_expected: &UsbFingerprint) -> Option<UsbObservation> {
    None
}

fn file_sha256(path: &Path) -> Result<String, AppError> {
    let mut file = File::open(path)
        .map_err(|error| engine(format!("读取看门狗程序失败 {}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| engine(format!("校验看门狗程序失败 {}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn guard_binary_is_current(expected: &str, target: &Path) -> Result<bool, AppError> {
    Ok(target.is_file() && file_sha256(target)? == *expected)
}

#[cfg(target_os = "windows")]
fn stop_previous_guard_for_refresh() -> Result<(), AppError> {
    remove_lease();
    let path = lock_path()?;
    wait_for_guard_lock_release(&path, &local_guard_dir()?.join(GUARD_EXE_NAME))
}

#[cfg(target_os = "windows")]
fn guard_lock_owner_is_live(path: &Path, expected_exe: &Path) -> Result<bool, AppError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(engine(format!("读取看门狗锁失败: {error}"))),
    };
    let pid = text.trim().parse::<u32>()
        .map_err(|error| engine(format!("看门狗锁中的进程编号无效: {error}")))?;
    // A numeric PID can belong to an unrelated process after the helper exits.
    // Query errors are not proof of staleness; retain the lock on access denial.
    guard_process_is_live_at(pid, expected_exe)
        .map_err(|error| engine(format!("无法确认看门狗锁所属进程 {pid}: {error}")))
}

#[cfg(target_os = "windows")]
fn guard_process_is_live_at(pid: u32, expected_exe: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject};
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        let code = unsafe { GetLastError() };
        return if code == ERROR_INVALID_PARAMETER { Ok(false) } else { Err(io::Error::from_raw_os_error(code as i32)) };
    }
    let process = OwnedProcessHandle(raw);
    match unsafe { WaitForSingleObject(process.0, 0) } {
        WAIT_OBJECT_0 => return Ok(false),
        WAIT_TIMEOUT => {},
        _ => return Err(io::Error::last_os_error()),
    }
    let mut buffer = vec![0_u16; 32_768];
    let mut length = buffer.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process.0, 0, buffer.as_mut_ptr(), &mut length) } == 0 {
        let error = io::Error::last_os_error();
        // A helper may exit between the liveness check and image query.
        return if unsafe { WaitForSingleObject(process.0, 0) } == WAIT_OBJECT_0 { Ok(false) } else { Err(error) };
    }
    let image = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length as usize]));
    Ok(codex_win_engine::same_windows_path(&image, expected_exe))
}

#[cfg(target_os = "windows")]
fn wait_for_guard_lock_release(path: &Path, expected_exe: &Path) -> Result<(), AppError> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match guard_lock_owner_is_live(path, expected_exe)? {
            true => {
                if std::time::Instant::now() >= deadline {
                    return Err(engine("旧版看门狗进程未在 5 秒内退出，无法安全刷新本地组件"));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false => {
                if let Err(error) = fs::remove_file(path) {
                    if error.kind() != io::ErrorKind::NotFound {
                        return Err(engine(format!("清理旧版看门狗锁失败: {error}")));
                    }
                } else {
                    log::info!("USB guard stale lock reclaimed before helper refresh");
                }
                return Ok(());
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn stop_previous_guard_for_refresh() -> Result<(), AppError> {
    Ok(())
}

fn ensure_local_guard_binary(current_exe: &Path, verified_digest: Option<String>) -> Result<PathBuf, AppError> {
    let dir = local_guard_dir()?;
    fs::create_dir_all(&dir).map_err(|error| engine(format!("创建本地看门狗目录失败: {error}")))?;
    let target = dir.join(GUARD_EXE_NAME);
    if codex_win_engine::same_windows_path(&target, current_exe) {
        return Ok(target);
    }
    let expected = match verified_digest {
        Some(digest) => digest,
        None => file_sha256(current_exe)?,
    };
    if guard_binary_is_current(&expected, &target)? {
        return Ok(target);
    }

    // The helper is a local copy of the manager executable. Earlier builds
    // only copied it when missing, so a machine could keep running stale lease
    // and path-normalization code forever after the USB bundle was upgraded.
    // Stop that exact old helper before replacing its image, then verify the
    // new bytes before issuing a fresh lease.
    let temp = dir.join(format!(
        "{GUARD_EXE_NAME}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    fs::copy(current_exe, &temp)
        .map_err(|error| engine(format!("复制新版本地看门狗失败: {error}")))?;
    if expected != file_sha256(&temp)? {
        let _ = fs::remove_file(&temp);
        return Err(engine("新版本地看门狗复制后校验不一致"));
    }
    if target.exists() {
        fs::remove_file(&target)
            .map_err(|error| engine(format!("替换旧版本地看门狗失败: {error}")))?;
    }
    if let Err(error) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(engine(format!("安装新版本地看门狗失败: {error}")));
    }
    if !guard_binary_is_current(&expected, &target)? {
        return Err(engine("本地看门狗更新后的完整性校验失败"));
    }
    Ok(target)
}

#[cfg(target_os = "windows")]
fn spawn_guard(executable: &Path, lease_path: &Path) -> Result<(), AppError> {
    Command::new(executable)
        .args([GUARD_ARG, "--lease-file", &lease_path.to_string_lossy()])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|error| engine(format!("启动本地看门狗失败: {error}")))
}

#[cfg(not(target_os = "windows"))]
fn spawn_guard(_executable: &Path, _lease_path: &Path) -> Result<(), AppError> {
    Err(AppError::UnsupportedPlatform)
}

#[cfg(target_os = "windows")]
fn finish_restricted_start(status: UsbGuardStatus) -> Result<UsbGuardStatus, AppError> {
    // Publish the restricted state before clearing a prior lease. The helper
    // refresh path only removes the lease and waits for the detached helper;
    // it never terminates the current manager process. Even if the status
    // write fails, still perform the lease/helper cleanup so an old authorized
    // session cannot survive a newly rejected startup.
    let status_write = write_status(&status);
    let lease_cleanup = stop_previous_guard_for_refresh();
    match (status_write, lease_cleanup) {
        (Ok(()), Ok(())) => Ok(status),
        (Err(status_error), Ok(())) => Err(status_error),
        (Ok(()), Err(cleanup_error)) => Err(cleanup_error),
        (Err(status_error), Err(cleanup_error)) => Err(engine(format!(
            "受限启动状态写入失败，且旧 U 盘租约清理失败：status={status_error}; cleanup={cleanup_error}"
        ))),
    }
}

#[cfg(target_os = "windows")]
fn revocation_restricted_status(
    observation: &UsbObservation,
    fingerprint: &UsbFingerprint,
    signed: bool,
    revocation_state: &str,
    state_version: Option<u64>,
    reinstall_allowed: bool,
    message: impl Into<String>,
) -> UsbGuardStatus {
    let message = message.into();
    let mut status = base_status("restricted", "not-running");
    status.removable = observation.removable;
    status.drive_root = observation.drive_root.clone();
    status.bundle_path = Some(observation.bundle_path.clone());
    status.bundle_relative_path = Some(fingerprint.bundle_relative_path.clone());
    status.signed = signed;
    status.signature_state = if signed {
        "valid".to_string()
    } else {
        "invalid".to_string()
    };
    status.codex_allowed = false;
    status.codex_block_reason = Some(message.clone());
    status.revocation_state = revocation_state.to_string();
    status.revocation_state_version = state_version;
    status.reinstall_allowed = reinstall_allowed;
    status.message = message;
    status
}

#[cfg(target_os = "windows")]
fn revoke_and_cleanup(
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
    state_version: u64,
    conflict: bool,
) -> Result<UsbGuardStatus, AppError> {
    revoke_and_cleanup_with(
        observation,
        bundle,
        license,
        fingerprint,
        state_version,
        conflict,
        finish_restricted_start,
        crate::app::usb_revocation_cleanup::cleanup_revoked_bundle,
    )
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn revoke_and_cleanup_with(
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
    state_version: u64,
    conflict: bool,
    mut finish: impl FnMut(UsbGuardStatus) -> Result<UsbGuardStatus, AppError>,
    mut cleanup: impl FnMut(
        &Path,
        &UsbLicense,
        &UsbFingerprint,
    ) -> Result<crate::app::usb_revocation_cleanup::CleanupReport, AppError>,
) -> Result<UsbGuardStatus, AppError> {
    let pending_state = if conflict {
        "status_conflict"
    } else {
        "revoked_cleanup_pending"
    };
    let pending_message = if conflict {
        "服务器状态出现同版本冲突，按已作废处理；正在锁定 Codex 并清理受管文件".to_string()
    } else {
        "服务器已确认此 U 盘作废；正在锁定 Codex 并清理受管文件".to_string()
    };
    // Publish the denial and remove any old helper lease before attempting to
    // close or delete the Codex payload. A failed status/helper handoff stops
    // the cleanup path.
    let pending = revocation_restricted_status(
        observation,
        fingerprint,
        true,
        pending_state,
        Some(state_version),
        false,
        pending_message,
    );
    let _ = finish(pending)?;

    match cleanup(bundle, license, fingerprint) {
        Ok(report) => {
            let complete = report.complete;
            let message = if complete {
                "U 盘许可证已作废，Codex 受管载荷已清理；授权回执仍保留在 U 盘中".to_string()
            } else {
                format!(
                    "U 盘许可证已作废，部分受管文件仍需清理；请保持 U 盘连接并重试。{}",
                    report.failed.join("；")
                )
            };
            let status = revocation_restricted_status(
                observation,
                fingerprint,
                true,
                if complete {
                    "revoked_cleaned"
                } else {
                    "revoked_cleanup_partial"
                },
                Some(state_version),
                false,
                message,
            );
            finish(status)
        }
        Err(error) => {
            let status = revocation_restricted_status(
                observation,
                fingerprint,
                true,
                "revoked_cleanup_partial",
                Some(state_version),
                false,
                format!("U 盘许可证已作废，清理未完成；请保持 U 盘连接并重试：{error}"),
            );
            finish(status)
        }
    }
}

#[cfg(target_os = "windows")]
fn handle_startup_revocation_decision(
    decision: &crate::app::usb_revocation::Decision,
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
) -> Option<Result<UsbGuardStatus, AppError>> {
    let result = handle_startup_revocation_decision_with(
        decision,
        observation,
        bundle,
        license,
        fingerprint,
        finish_restricted_start,
        crate::app::usb_revocation_cleanup::cleanup_revoked_bundle,
    );
    if result.as_ref().is_some_and(cleanup_result_needs_retry) {
        log_initial_cleanup_retry_detail(result.as_ref().expect("checked some"));
        let state_version = match decision {
            crate::app::usb_revocation::Decision::Revoked { state_version } => *state_version,
            crate::app::usb_revocation::Decision::StatusConflict { state_version } => {
                *state_version
            }
            _ => return result,
        };
        match cleanup_retry_identity(observation, bundle, license, fingerprint, state_version) {
            Ok(identity) => ensure_revocation_cleanup_retry_worker(identity),
            Err(error) => log::error!("USB 作废清理未完成，无法建立安全的后台重试身份：{error}"),
        }
    }
    result
}

#[cfg(target_os = "windows")]
fn handle_startup_revocation_decision_with(
    decision: &crate::app::usb_revocation::Decision,
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
    finish: impl FnMut(UsbGuardStatus) -> Result<UsbGuardStatus, AppError>,
    cleanup: impl FnMut(
        &Path,
        &UsbLicense,
        &UsbFingerprint,
    ) -> Result<crate::app::usb_revocation_cleanup::CleanupReport, AppError>,
) -> Option<Result<UsbGuardStatus, AppError>> {
    let (state_version, conflict) = match decision {
        crate::app::usb_revocation::Decision::Revoked { state_version } => (*state_version, false),
        crate::app::usb_revocation::Decision::StatusConflict { state_version } => {
            (*state_version, true)
        }
        _ => return None,
    };
    Some(revoke_and_cleanup_with(
        observation,
        bundle,
        license,
        fingerprint,
        state_version,
        conflict,
        finish,
        cleanup,
    ))
}

#[cfg(all(target_os = "windows", test))]
pub(crate) fn handle_startup_revocation_decision_for_test(
    decision: &crate::app::usb_revocation::Decision,
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
    cleanup: impl FnMut(
        &Path,
        &UsbLicense,
        &UsbFingerprint,
    ) -> Result<crate::app::usb_revocation_cleanup::CleanupReport, AppError>,
) -> Option<Result<UsbGuardStatus, AppError>> {
    handle_startup_revocation_decision_with(
        decision,
        observation,
        bundle,
        license,
        fingerprint,
        Ok,
        cleanup,
    )
}

#[cfg(target_os = "windows")]
pub fn start_for_manager() -> Result<UsbGuardStatus, AppError> {
    start_manager_guard(false, None)
}

#[cfg(target_os = "windows")]
pub(crate) fn start_for_manager_on_open(proof: Option<PreflightLicense>) -> Result<UsbGuardStatus, AppError> {
    start_manager_guard(true, proof)
}

#[cfg(target_os = "windows")]
fn start_manager_guard(allow_installed_reopen: bool, proof: Option<PreflightLicense>) -> Result<UsbGuardStatus, AppError> {
    let started = std::time::Instant::now();
    let result = start_for_manager_inner(allow_installed_reopen, proof);
    log::info!("USB check stage=guard_total pid={} manager_open={} result={} elapsed_ms={}",
        std::process::id(), allow_installed_reopen,
        result.as_ref().map(|status| status.status.as_str()).unwrap_or("error"), started.elapsed().as_millis());
    if crate::app::usb_revocation::has_pending_revocation() {
        ensure_pending_revocation_retry_worker();
    }
    // Publish a terminal failure in memory before exposing persisted status.
    // A stale authorized status.json cannot override an initialization error.
    STARTUP_INTEGRITY.lock().unwrap_or_else(|error| error.into_inner()).finish(&result);
    result
}

#[cfg(target_os = "windows")]
struct PendingRevocationRetryWorker {
    cancel: std::sync::mpsc::Sender<()>,
    join: std::thread::JoinHandle<()>,
}

#[cfg(target_os = "windows")]
static PENDING_REVOCATION_RETRY_WORKER: std::sync::Mutex<Option<PendingRevocationRetryWorker>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "windows")]
fn ensure_pending_revocation_retry_worker() {
    let mut slot = PENDING_REVOCATION_RETRY_WORKER
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if slot
        .as_ref()
        .is_some_and(|worker| !worker.join.is_finished())
    {
        return;
    }
    if let Some(finished) = slot.take() {
        let _ = finished.join.join();
    }
    let (cancel, receiver) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        let mut delay_seconds = 1_u64;
        loop {
            match receiver.recv_timeout(Duration::from_secs(delay_seconds)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            if !crate::app::usb_revocation::has_pending_revocation() {
                break;
            }
            if let Err(error) = retry_pending_revocation_once() {
                log::warn!("USB 作废状态后台持久化重试失败：{error}");
            }
            if !crate::app::usb_revocation::has_pending_revocation() {
                break;
            }
            delay_seconds = (delay_seconds.saturating_mul(2)).min(10);
        }
    });
    *slot = Some(PendingRevocationRetryWorker { cancel, join });
}

#[cfg(target_os = "windows")]
fn stop_pending_revocation_retry_worker() {
    let worker = PENDING_REVOCATION_RETRY_WORKER
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take();
    if let Some(worker) = worker {
        let _ = worker.cancel.send(());
        if worker.join.thread().id() != std::thread::current().id() {
            let _ = worker.join.join();
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn stop_pending_revocation_retry_worker() {}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
struct RevocationCleanupRetryIdentity {
    observation: UsbObservation,
    canonical_bundle_path: PathBuf,
    installation_id: String,
    license_signature_sha256: String,
    fingerprint: UsbFingerprint,
    state_version: u64,
}

#[cfg(target_os = "windows")]
struct RevocationCleanupRetryWorker {
    identity: RevocationCleanupRetryIdentity,
    cancel: std::sync::mpsc::Sender<()>,
    join: std::thread::JoinHandle<()>,
}

#[cfg(target_os = "windows")]
static REVOCATION_CLEANUP_RETRY_WORKER: std::sync::Mutex<Option<RevocationCleanupRetryWorker>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "windows")]
fn cleanup_retry_identity(
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
    state_version: u64,
) -> Result<RevocationCleanupRetryIdentity, AppError> {
    if !observation.removable || observation.fingerprint.as_ref() != Some(fingerprint) {
        return Err(engine("初始作废身份不是已验证的 removable USB"));
    }
    let canonical_bundle_path = fs::canonicalize(bundle)
        .map_err(|error| engine(format!("无法固定作废清理重试路径：{error}")))?;
    let license_signature_sha256 =
        license_core::license_signature_sha256(license).map_err(map_license_error)?;
    Ok(RevocationCleanupRetryIdentity {
        observation: observation.clone(),
        canonical_bundle_path,
        installation_id: license.installation_id.clone(),
        license_signature_sha256,
        fingerprint: fingerprint.clone(),
        state_version,
    })
}

#[cfg(target_os = "windows")]
fn cleanup_result_needs_retry(result: &Result<UsbGuardStatus, AppError>) -> bool {
    match result {
        Ok(status) => status.revocation_state == "revoked_cleanup_partial",
        Err(_) => true,
    }
}

#[cfg(target_os = "windows")]
fn log_initial_cleanup_retry_detail(result: &Result<UsbGuardStatus, AppError>) {
    match result {
        Ok(status) => log::warn!("USB 作废清理首轮未完成，后台将重试：{}", status.message),
        Err(error) => log::warn!("USB 作废清理首轮失败，后台将重试：{error}"),
    }
}

#[cfg(target_os = "windows")]
fn revoke_and_cleanup_with_retry(
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    fingerprint: &UsbFingerprint,
    state_version: u64,
    conflict: bool,
) -> Result<UsbGuardStatus, AppError> {
    let result = revoke_and_cleanup(
        observation,
        bundle,
        license,
        fingerprint,
        state_version,
        conflict,
    );
    if cleanup_result_needs_retry(&result) {
        log_initial_cleanup_retry_detail(&result);
        match cleanup_retry_identity(observation, bundle, license, fingerprint, state_version) {
            Ok(identity) => ensure_revocation_cleanup_retry_worker(identity),
            Err(error) => log::error!("USB 作废清理未完成，无法建立安全的后台重试身份：{error}"),
        }
    }
    result
}

#[cfg(target_os = "windows")]
fn cleanup_retry_identity_matches(
    identity: &RevocationCleanupRetryIdentity,
    observation: &UsbObservation,
    canonical_bundle_path: &Path,
    license: &UsbLicense,
    signed: bool,
    signature_sha256: &str,
) -> bool {
    observation.removable
        && observation.fingerprint.as_ref() == Some(&identity.fingerprint)
        && codex_win_engine::same_windows_path(
            &identity.canonical_bundle_path,
            canonical_bundle_path,
        )
        && signed
        && license.installation_id == identity.installation_id
        && signature_sha256 == identity.license_signature_sha256
        && license.fingerprint == identity.fingerprint
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum CleanupRetryOutcome {
    Retry { phase: &'static str, detail: String },
    Complete,
    Stop { phase: &'static str, detail: String },
}

#[cfg(target_os = "windows")]
fn cleanup_for_verified_decision_with(
    decision: &crate::app::usb_revocation::Decision,
    cleanup: impl FnOnce(u64, bool) -> CleanupRetryOutcome,
) -> Option<CleanupRetryOutcome> {
    match decision {
        crate::app::usb_revocation::Decision::Revoked { state_version } => {
            Some(cleanup(*state_version, false))
        }
        crate::app::usb_revocation::Decision::StatusConflict { state_version } => {
            Some(cleanup(*state_version, true))
        }
        _ => None,
    }
}

#[cfg(target_os = "windows")]
fn run_cleanup_retry_loop_with(
    mut cancelled: impl FnMut(Duration) -> bool,
    mut attempt: impl FnMut() -> CleanupRetryOutcome,
    mut report_retry: impl FnMut(&'static str, &str, u64),
) {
    let mut delay = Duration::from_secs(1);
    let mut retries = 0_u64;
    loop {
        if cancelled(delay) {
            break;
        }
        match attempt() {
            CleanupRetryOutcome::Complete | CleanupRetryOutcome::Stop { .. } => break,
            CleanupRetryOutcome::Retry { phase, detail } => {
                retries = retries.saturating_add(1);
                if retries == 1 || retries.is_multiple_of(5) {
                    report_retry(phase, &detail, retries);
                }
                delay = delay.saturating_mul(2).min(Duration::from_secs(30));
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn cleanup_retry_targets_match(
    left: &RevocationCleanupRetryIdentity,
    right: &RevocationCleanupRetryIdentity,
) -> bool {
    left.installation_id == right.installation_id
        && left.license_signature_sha256 == right.license_signature_sha256
        && left.fingerprint == right.fingerprint
        && codex_win_engine::same_windows_path(
            &left.canonical_bundle_path,
            &right.canonical_bundle_path,
        )
}

#[cfg(target_os = "windows")]
fn ensure_revocation_cleanup_retry_worker(identity: RevocationCleanupRetryIdentity) {
    let mut slot = REVOCATION_CLEANUP_RETRY_WORKER
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(worker) = slot.as_ref().filter(|worker| !worker.join.is_finished()) {
        if cleanup_retry_targets_match(&worker.identity, &identity) {
            return;
        }
        log::error!("USB 作废清理重试已绑定另一安装身份；拒绝启动并行清理 worker");
        return;
    }
    if let Some(finished) = slot.take() {
        let _ = finished.join.join();
    }
    log::info!("USB 作废清理后台重试已启动；管理器会话保持锁定");
    let (cancel, receiver) = std::sync::mpsc::channel();
    let worker_identity = identity.clone();
    let join = std::thread::spawn(move || {
        run_cleanup_retry_loop_with(
            |delay| match receiver.recv_timeout(delay) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => true,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => false,
            },
            || retry_revocation_cleanup_once(&worker_identity),
            |phase, detail, retry| {
                log::warn!("USB 作废清理重试未完成 phase={phase} retry={retry}: {detail}")
            },
        );
    });
    *slot = Some(RevocationCleanupRetryWorker {
        identity,
        cancel,
        join,
    });
}

#[cfg(target_os = "windows")]
fn stop_revocation_cleanup_retry_worker() {
    let worker = REVOCATION_CLEANUP_RETRY_WORKER
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take();
    if let Some(worker) = worker {
        let _ = worker.cancel.send(());
        if worker.join.thread().id() != std::thread::current().id() {
            let _ = worker.join.join();
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn stop_revocation_cleanup_retry_worker() {}

#[cfg(target_os = "windows")]
fn retry_revocation_cleanup_once(identity: &RevocationCleanupRetryIdentity) -> CleanupRetryOutcome {
    use crate::app::usb_revocation::Decision;

    let observed_at_captured_path = match observe_windows_bundle(&identity.canonical_bundle_path) {
        Ok(observation) => observation,
        Err(_error) if !identity.canonical_bundle_path.exists() => {
            return CleanupRetryOutcome::Retry {
                phase: "usb_not_present",
                detail: "等待原 U 盘重新连接".to_string(),
            };
        }
        Err(error) => {
            return CleanupRetryOutcome::Retry {
                phase: "usb_reobserve_failed",
                detail: error.to_string(),
            };
        }
    };
    let observed_path = PathBuf::from(&observed_at_captured_path.bundle_path);
    let canonical_observed_path = match fs::canonicalize(&observed_path) {
        Ok(path) => path,
        Err(error) => {
            return CleanupRetryOutcome::Retry {
                phase: "usb_canonicalize_failed",
                detail: error.to_string(),
            };
        }
    };
    if !observed_at_captured_path.removable
        || !codex_win_engine::same_windows_path(
            &identity.canonical_bundle_path,
            &canonical_observed_path,
        )
        || observed_at_captured_path.fingerprint.as_ref() != Some(&identity.fingerprint)
    {
        return stop_cleanup_retry_for_identity_change(
            identity,
            "观察到的 removable USB、完整指纹或 canonical bundle path 与启动时不一致",
        );
    }
    // Re-scan removable volumes as well as probing the captured path. This
    // rejects an ambiguous duplicate instead of selecting one by drive order.
    let Some(observation) = scan_removable_for(&identity.fingerprint) else {
        return CleanupRetryOutcome::Retry {
            phase: "usb_not_uniquely_observed",
            detail: "原 removable USB 暂时无法唯一识别，Codex 仍锁定".to_string(),
        };
    };
    let bundle_root = PathBuf::from(&observation.bundle_path);
    let canonical_bundle_path = match fs::canonicalize(&bundle_root) {
        Ok(path) => path,
        Err(error) => {
            return CleanupRetryOutcome::Retry {
                phase: "usb_canonicalize_failed",
                detail: error.to_string(),
            };
        }
    };
    if !observation.removable
        || observation.fingerprint.as_ref() != Some(&identity.fingerprint)
        || !codex_win_engine::same_windows_path(
            &identity.canonical_bundle_path,
            &canonical_bundle_path,
        )
    {
        return stop_cleanup_retry_for_identity_change(
            identity,
            "重新扫描到的 removable USB 路径或完整指纹已变化",
        );
    }
    let license = match read_license(&bundle_root) {
        Ok(Some(license)) => license,
        Ok(None) => {
            return stop_cleanup_retry_for_identity_change(identity, "许可证文件已移除");
        }
        Err(error) => {
            return CleanupRetryOutcome::Retry {
                phase: "license_read_failed",
                detail: error.to_string(),
            };
        }
    };
    let signed = match validate_license(&license, &identity.fingerprint) {
        Ok(signed) => signed,
        Err(error) => {
            return stop_cleanup_retry_for_identity_change(
                identity,
                &format!("许可证重验失败：{error}"),
            );
        }
    };
    let signature_sha256 = match license_core::license_signature_sha256(&license) {
        Ok(digest) => digest,
        Err(error) => {
            return stop_cleanup_retry_for_identity_change(
                identity,
                &format!("许可证签名摘要计算失败：{error}"),
            );
        }
    };
    if !cleanup_retry_identity_matches(
        identity,
        &observation,
        &canonical_bundle_path,
        &license,
        signed,
        &signature_sha256,
    ) {
        return stop_cleanup_retry_for_identity_change(
            identity,
            "installation_id、签名摘要、许可证签名或完整 fingerprint 已变化",
        );
    }
    let decision = match crate::app::usb_revocation::check_startup(
        &bundle_root,
        &license,
        &identity.fingerprint,
    ) {
        Ok(decision) => decision,
        Err(error) => {
            return CleanupRetryOutcome::Retry {
                phase: "revocation_revalidation_failed",
                detail: error,
            };
        }
    };
    if let Some(outcome) = cleanup_for_verified_decision_with(&decision, |version, conflict| {
        cleanup_retry_cleanup(
            identity,
            &observation,
            &bundle_root,
            &license,
            version,
            conflict,
        )
    }) {
        return outcome;
    }
    match decision {
        Decision::Revoked { .. } | Decision::StatusConflict { .. } => unreachable!(),
        Decision::ActiveOnline { state_version }
        | Decision::ActiveOffline {
            state_version: Some(state_version),
        } => stop_cleanup_retry_for_state_change(
            identity,
            Some(state_version),
            "已验证到新的有效授权状态。为保持本次会话安全，Codex 仍锁定；请关闭并重新打开管理器重新校验。",
        ),
        Decision::ActiveOffline {
            state_version: None,
        }
        | Decision::LegacyUnenrolled
        | Decision::RegistrationRequiredRepair => stop_cleanup_retry_for_state_change(
            identity,
            None,
            "当前已无法证明作废状态仍然有效。Codex 仍锁定；请关闭并重新打开管理器重新校验。",
        ),
        Decision::RevokedPersistencePending {
            state_version,
            message,
        } => {
            let status = revocation_restricted_status(
                &identity.observation,
                &identity.fingerprint,
                true,
                "revocation_persist_pending",
                Some(state_version),
                false,
                format!("作废回执仍未能安全同步；Codex 保持锁定并重试：{message}"),
            );
            let _ = finish_restricted_start(status);
            CleanupRetryOutcome::Retry {
                phase: "revocation_persist_pending",
                detail: message,
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn cleanup_retry_cleanup(
    identity: &RevocationCleanupRetryIdentity,
    observation: &UsbObservation,
    bundle: &Path,
    license: &UsbLicense,
    state_version: u64,
    conflict: bool,
) -> CleanupRetryOutcome {
    match revoke_and_cleanup(
        observation,
        bundle,
        license,
        &identity.fingerprint,
        state_version,
        conflict,
    ) {
        Ok(status) if status.revocation_state == "revoked_cleaned" => {
            log::info!("USB 作废清理重试完成；当前管理器会话仍保持锁定");
            CleanupRetryOutcome::Complete
        }
        Ok(status) => CleanupRetryOutcome::Retry {
            phase: "cleanup_partial",
            detail: status.message,
        },
        Err(error) => CleanupRetryOutcome::Retry {
            phase: "cleanup_failed",
            detail: error.to_string(),
        },
    }
}

#[cfg(target_os = "windows")]
fn stop_cleanup_retry_for_identity_change(
    identity: &RevocationCleanupRetryIdentity,
    detail: &str,
) -> CleanupRetryOutcome {
    log::error!("USB 作废清理重试身份发生变化，拒绝删除：{detail}");
    let status = revocation_restricted_status(
        &identity.observation,
        &identity.fingerprint,
        true,
        "revoked_cleanup_partial",
        Some(identity.state_version),
        false,
        format!(
            "检测到 U 盘身份或安装路径与作废时不同，已停止后台清理；Codex 仍锁定。请关闭并重新打开管理器重新验证。{detail}"
        ),
    );
    let _ = finish_restricted_start(status);
    CleanupRetryOutcome::Stop {
        phase: "identity_changed",
        detail: detail.to_string(),
    }
}

#[cfg(target_os = "windows")]
fn stop_cleanup_retry_for_state_change(
    identity: &RevocationCleanupRetryIdentity,
    state_version: Option<u64>,
    message: &str,
) -> CleanupRetryOutcome {
    log::info!("USB 作废清理重试未再次确认 revoked/StatusConflict；停止删除并保持当前会话锁定");
    let status = revocation_restricted_status(
        &identity.observation,
        &identity.fingerprint,
        true,
        "revocation_persisted_restart_required",
        state_version,
        false,
        message,
    );
    let _ = finish_restricted_start(status);
    CleanupRetryOutcome::Stop {
        phase: "authorization_state_changed",
        detail: "未再次确认最高状态仍为 revoked/StatusConflict；停止删除并保留 restricted 会话"
            .to_string(),
    }
}

#[cfg(target_os = "windows")]
fn retry_pending_revocation_once() -> Result<(), AppError> {
    use crate::app::usb_revocation::Decision;

    let executable = std::env::current_exe()
        .map_err(|error| engine(format!("无法确定作废重试的管理器路径：{error}")))?;
    let Some(bundle) = bundle_root_for_executable(&executable) else {
        return Ok(());
    };
    let observation = match observe_windows_bundle(&bundle) {
        Ok(observation) => observation,
        Err(_) => return Ok(()),
    };
    let Some(fingerprint) = observation.fingerprint.as_ref() else {
        return Ok(());
    };
    let bundle_root = PathBuf::from(&observation.bundle_path);
    let license = match read_license(&bundle_root) {
        Ok(Some(license)) => license,
        _ => return Ok(()),
    };
    let signed = match validate_license(&license, fingerprint) {
        Ok(signed) => signed,
        Err(_) => return Ok(()),
    };
    let current_license_digest = match license_core::license_signature_sha256(&license) {
        Ok(digest) => digest,
        Err(_) => return Ok(()),
    };
    let Some(expected) = crate::app::usb_revocation::pending_revocation_identity_for_installation(
        &license.installation_id,
    ) else {
        return Ok(());
    };
    if !signed
        || license.installation_id != expected.installation_id
        || current_license_digest != expected.license_signature_sha256
        || *fingerprint != expected.fingerprint
    {
        return Ok(());
    }
    match crate::app::usb_revocation::check_startup(&bundle_root, &license, fingerprint)
        .map_err(|error| engine(format!("待持久化状态重试失败：{error}")))?
    {
        Decision::RevokedPersistencePending {
            state_version,
            message,
        } => {
            let status = revocation_restricted_status(
                &observation,
                fingerprint,
                true,
                "revocation_persist_pending",
                Some(state_version),
                false,
                format!(
                    "已验签的作废回执尚未能同时写入 U 盘和本机；Codex 保持锁定并继续重试：{message}"
                ),
            );
            finish_restricted_start(status)?;
        }
        Decision::Revoked { state_version } => {
            revoke_and_cleanup_with_retry(
                &observation,
                &bundle_root,
                &license,
                fingerprint,
                state_version,
                false,
            )?;
        }
        Decision::StatusConflict { state_version } => {
            revoke_and_cleanup_with_retry(
                &observation,
                &bundle_root,
                &license,
                fingerprint,
                state_version,
                true,
            )?;
        }
        Decision::ActiveOnline { state_version }
        | Decision::ActiveOffline {
            state_version: Some(state_version),
        } => {
            // Persisting the two copies completes the retry, but this worker
            // never turns the restricted session into an authorized lease.
            let status = revocation_restricted_status(
                &observation,
                fingerprint,
                true,
                "revocation_persisted_restart_required",
                Some(state_version),
                false,
                "授权状态已安全写入 U 盘和本机。为重新使用 Codex，请关闭并重新打开管理器完成常规校验。",
            );
            finish_restricted_start(status)?;
        }
        Decision::ActiveOffline {
            state_version: None,
        } => {
            let status = revocation_restricted_status(
                &observation,
                fingerprint,
                true,
                "revocation_persisted_restart_required",
                None,
                false,
                "作废状态已安全同步，但当前没有可授权的 active 回执。Codex 仍保持锁定。",
            );
            finish_restricted_start(status)?;
        }
        Decision::LegacyUnenrolled | Decision::RegistrationRequiredRepair => {
            let status = revocation_restricted_status(
                &observation,
                fingerprint,
                true,
                "revocation_persisted_restart_required",
                None,
                false,
                "状态同步已完成，但当前授权不能开放 Codex；请重新打开管理器重试完整校验。",
            );
            finish_restricted_start(status)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn manager_open_full_check_reason(bundle: &Path, local: Option<&Path>) -> Option<&'static str> {
    let Some(local) = local else { return Some("full_local_dir_unavailable"); };
    for (dir, reason) in [
        (local.join("install-transactions"), "full_install_transaction"),
        (local.join("msix-policy-transactions"), "full_policy_transaction"),
        (bundle.join(".staging"), "full_update_staging"),
        (bundle.join("apps/.codex-app-manager-staging"), "full_portable_staging"),
    ] {
        match fs::read_dir(dir) {
            Ok(mut entries) => if entries.next().is_some() { return Some(reason); },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Some(reason),
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn timed_integrity<T>(mode: &str, verify: impl FnOnce() -> Result<T, AppError>) -> Result<T, AppError> {
    let started = std::time::Instant::now();
    let result = verify();
    log::info!("USB check stage=integrity pid={} mode={mode} ok={} elapsed_ms={}",
        std::process::id(), result.is_ok(), started.elapsed().as_millis());
    result
}

#[cfg(target_os = "windows")]
fn start_for_manager_inner(allow_installed_reopen: bool, proof: Option<PreflightLicense>) -> Result<UsbGuardStatus, AppError> {
    let binding_started = std::time::Instant::now();
    let executable =
        std::env::current_exe().map_err(|error| engine(format!("无法确定安装器路径: {error}")))?;
    let Some(bundle_root) = bundle_root_for_executable(&executable) else {
        let mut status = base_status("unsupported", "not-running");
        status.message = "未找到离线安装器根目录，U 盘绑定未启用".to_string();
        return finish_restricted_start(status);
    };
    let observation = observe_windows_bundle(&bundle_root)?;
    let Some(fingerprint) = observation.fingerprint.clone() else {
        let mut status = base_status("unsupported", "not-running");
        status.removable = observation.removable;
        status.drive_root = observation.drive_root;
        status.bundle_path = Some(observation.bundle_path);
        return finish_restricted_start(status);
    };
    let observed_bundle_root = PathBuf::from(&observation.bundle_path);
    validate_bundle_policy_binding(&observed_bundle_root)?;
    let revocation_policy = match crate::app::usb_revocation::policy(&observed_bundle_root) {
        Ok(policy) => policy,
        Err(error) => {
            let status = revocation_restricted_status(
                &observation,
                &fingerprint,
                false,
                "local_invalid",
                None,
                false,
                format!("U 盘撤销策略无法验证，Codex 已锁定：{error}"),
            );
            return finish_restricted_start(status);
        }
    };

    let existing_license = match read_license(&observed_bundle_root) {
        Ok(value) => value,
        Err(error) => {
            let mut status = base_status("mismatch", "not-running");
            status.removable = true;
            status.drive_root = observation.drive_root;
            status.bundle_path = Some(observation.bundle_path);
            status.bundle_relative_path = Some(fingerprint.bundle_relative_path);
            status.signature_state = "invalid".to_string();
            status.codex_block_reason = Some(error.to_string());
            status.message = error.to_string();
            return finish_restricted_start(status);
        }
    };
    let (license, signed) = match existing_license {
        Some(license) => match validate_current_license(&license, &fingerprint, proof.as_ref()) {
            Ok(signed) => (license, signed),
            Err(error) => {
                let mut status = base_status("mismatch", "not-running");
                status.removable = true;
                status.drive_root = observation.drive_root;
                status.bundle_path = Some(observation.bundle_path);
                status.bundle_relative_path = Some(fingerprint.bundle_relative_path);
                mark_invalid_license(&mut status, error.to_string());
                return finish_restricted_start(status);
            }
        },
        None if signed_required()
            || revocation_policy == crate::app::usb_revocation::RegistrationPolicy::Required =>
        {
            let mut status = base_status("mismatch", "not-running");
            status.removable = true;
            status.drive_root = observation.drive_root;
            status.bundle_path = Some(observation.bundle_path);
            status.bundle_relative_path = Some(fingerprint.bundle_relative_path);
            status.signature_state = "missing".to_string();
            status.revocation_state = "registration_required_repair".to_string();
            status.codex_block_reason = Some(if signed_required() {
                "SignedRequired 构建缺少 usb-license.json".to_string()
            } else {
                "schemaVersion=3 U 盘缺少有效签名许可证，需修复后再使用".to_string()
            });
            status.message = status.codex_block_reason.clone().unwrap_or_default();
            return finish_restricted_start(status);
        }
        None => {
            let license = new_unsigned_license(fingerprint.clone());
            write_license(&observed_bundle_root, &license)?;
            log::warn!(
                "USB license auto-enrolled as unsigned; sign release bundles before shipping"
            );
            (license, false)
        }
    };

    log::info!("USB check stage=binding pid={} signed={} elapsed_ms={}",
        std::process::id(), signed, binding_started.elapsed().as_millis());
    let mut revocation_state =
        if revocation_policy == crate::app::usb_revocation::RegistrationPolicy::LegacyUnenrolled {
            "remote_unenrolled".to_string()
        } else {
            "not-applicable".to_string()
        };
    let mut revocation_state_version = None;
    let mut integrity_verified = false;
    let mut verified_manager_digest = None;

    if revocation_policy == crate::app::usb_revocation::RegistrationPolicy::Required {
        if !signed {
            let status = revocation_restricted_status(
                &observation,
                &fingerprint,
                false,
                "registration_required_repair",
                None,
                false,
                "schemaVersion=3 U 盘必须有有效签名许可证和登记声明，未建立 Codex 租约".to_string(),
            );
            return finish_restricted_start(status);
        }
        let snapshot = match crate::app::usb_revocation::local_snapshot(
            &observed_bundle_root,
            &license,
            &fingerprint,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    "local_invalid",
                    None,
                    false,
                    format!("本地签名状态无法验证，Codex 已锁定：{error}"),
                );
                return finish_restricted_start(status);
            }
        };
        let has_revoked_history = snapshot.had_verified_revoked_history;
        let locally_revoked = matches!(
            snapshot.decision,
            Some(crate::app::usb_revocation::Decision::Revoked { .. })
                | Some(crate::app::usb_revocation::Decision::StatusConflict { .. })
        );
        let recovery_report = if has_revoked_history {
            match timed_integrity("revoked_history", || crate::app::usb_bundle::verify_revocation_recovery_bundle(
                &observed_bundle_root,
                &license,
                &fingerprint,
            )) {
                Ok(report) => Some(report),
                Err(error) => {
                    let status = revocation_restricted_status(
                        &observation,
                        &fingerprint,
                        true,
                        "local_invalid",
                        None,
                        false,
                        format!(
                            "发现历史作废回执，但 U 盘不满足受控恢复校验；Codex 已锁定：{error}"
                        ),
                    );
                    return finish_restricted_start(status);
                }
            }
        } else {
            None
        };
        let recovery_payload_missing = recovery_report.as_ref().is_some_and(|report| {
            !report.payload_path.is_file()
                || !observed_bundle_root
                    .join(USB_APPS_DIR_NAME)
                    .join("Codex")
                    .is_dir()
        });

        // A prior verified revoked receipt permits an offline revoked lock and
        // narrow cleanup even if registration needs repair. Active/reinstall
        // paths always require a valid current registration.
        if has_revoked_history && !locally_revoked {
            if let Err(error) = crate::app::usb_revocation::load_registration(
                &observed_bundle_root,
                &license,
                &fingerprint,
            ) {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    "registration_required_repair",
                    None,
                    false,
                    format!("登记声明缺失或无效，Codex 操作已锁定：{error}"),
                );
                return finish_restricted_start(status);
            }
        }

        if !locally_revoked && !recovery_payload_missing {
            // Opening the manager consumes the same release files on a new or a known host.
            // Install/update and any pending recovery still verify their deployment inputs.
            let full_reason = if allow_installed_reopen && signed_required() && signed
                && fingerprint.anchor_schema == ANCHOR_SCHEMA_V3 && !has_revoked_history
            {
                manager_open_full_check_reason(&observed_bundle_root, super::paths::data_dir().as_deref())
            } else if has_revoked_history { Some("full_revoked_history") } else { Some("full") };
            let mode = full_reason.unwrap_or(if snapshot.has_verified_host_receipt { "host_open" } else { "first_host_open" });
            let checked = timed_integrity(mode, || {
                let digest = if full_reason.is_none() {
                    super::usb_bundle::verify_manager_open(&observed_bundle_root, &fingerprint.anchor_sha256)?
                } else {
                    let report = verify_runtime_bundle_integrity(&observed_bundle_root)?;
                    if !report.anchor_sha256.eq_ignore_ascii_case(&fingerprint.anchor_sha256) {
                        return Err(engine("启动校验期间 U 盘清单发生变化"));
                    }
                    super::usb_manager_update::overlay().map(|(_, v)| v.sha256.clone()).unwrap_or(report.manager_digest)
                };
                if !super::usb_manager_update::matches_base(&observed_bundle_root, &fingerprint.anchor_sha256, &license.installation_id) {
                    return Err(engine("启动期间管理器绑定发生变化"));
                }
                if super::usb_manager_update::overlay().is_none()
                    && !codex_win_engine::same_windows_path(&executable, &observed_bundle_root.join("CodexAppManager.exe"))
                    && file_sha256(&executable)? != digest {
                    return Err(engine("运行中的管理器与当前签名发布不符"));
                }
                verified_manager_digest = Some(digest);
                Ok(())
            });
            if let Err(error) = checked {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    "local_invalid",
                    None,
                    false,
                    format!("U 盘内容校验失败，Codex 已锁定：{error}"),
                );
                return finish_restricted_start(status);
            }
            integrity_verified = true;
        }

        let started = std::time::Instant::now();
        let decision = crate::app::usb_revocation::check_startup(&observed_bundle_root, &license, &fingerprint);
        log::info!("USB check stage=revocation pid={} decision_received={} elapsed_ms={}",
            std::process::id(), decision.is_ok(), started.elapsed().as_millis());
        let decision = match decision {
            Ok(decision) => decision,
            Err(error) => {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    if locally_revoked {
                        "revoked_cleanup_partial"
                    } else {
                        "local_invalid"
                    },
                    None,
                    false,
                    format!("无法完成签名状态校验，Codex 已锁定：{error}"),
                );
                return finish_restricted_start(status);
            }
        };
        if let Some(result) = handle_startup_revocation_decision(
            &decision,
            &observation,
            &observed_bundle_root,
            &license,
            &fingerprint,
        ) {
            return result;
        }
        match decision {
            crate::app::usb_revocation::Decision::Revoked { .. }
            | crate::app::usb_revocation::Decision::StatusConflict { .. } => {
                unreachable!("revoked decisions are handled before startup continues")
            }
            crate::app::usb_revocation::Decision::RevokedPersistencePending {
                state_version,
                message,
            } => {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    "revocation_persist_pending",
                    Some(state_version),
                    false,
                    format!(
                        "已收到有效作废回执，但暂时无法同时保存到 U 盘和本机；Codex 操作持续锁定，正在重试：{message}"
                    ),
                );
                return finish_restricted_start(status);
            }
            crate::app::usb_revocation::Decision::RegistrationRequiredRepair => {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    "registration_required_repair",
                    None,
                    false,
                    "登记声明缺失或验证失败。修复签名登记后，管理器才能检查授权状态。".to_string(),
                );
                return finish_restricted_start(status);
            }
            crate::app::usb_revocation::Decision::ActiveOnline { state_version } => {
                revocation_state = "active_online".to_string();
                revocation_state_version = Some(state_version);
            }
            crate::app::usb_revocation::Decision::ActiveOffline { state_version } => {
                revocation_state = "active_offline".to_string();
                revocation_state_version = state_version;
            }
            crate::app::usb_revocation::Decision::LegacyUnenrolled => {
                return finish_restricted_start(revocation_restricted_status(
                    &observation, &fingerprint, true, "registration_required_repair", None, false,
                    "启动期间 U 盘登记策略发生变化，请重新打开管理器。",
                ));
            }
        }

        if has_revoked_history {
            let higher_active = revocation_state_version.is_some_and(|version| {
                snapshot
                    .highest_verified_revoked_version
                    .is_some_and(|revoked_version| version > revoked_version)
            });
            if !higher_active {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    "revoked_cleanup_partial",
                    revocation_state_version,
                    false,
                    "当前状态尚未证明高于历史作废状态，Codex 仍保持锁定".to_string(),
                );
                return finish_restricted_start(status);
            }
            if recovery_payload_missing {
                let status = revocation_restricted_status(
                    &observation,
                    &fingerprint,
                    true,
                    "reactivated_payload_missing",
                    revocation_state_version,
                    true,
                    "授权已恢复，但 Codex 安装载荷不完整；仅可通过管理器下载并重新安装 Codex"
                        .to_string(),
                );
                return finish_restricted_start(status);
            }
        }
    } else if let Err(error) = timed_integrity("legacy", || verify_runtime_bundle_integrity(&observed_bundle_root)) {
        let mut status = base_status("mismatch", "not-running");
        status.removable = true;
        status.drive_root = observation.drive_root;
        status.bundle_path = Some(observation.bundle_path);
        status.bundle_relative_path = Some(fingerprint.bundle_relative_path);
        status.signature_state = "invalid".to_string();
        status.revocation_state = "local_invalid".to_string();
        status.codex_block_reason = Some(error.to_string());
        status.message = error.to_string();
        return finish_restricted_start(status);
    } else {
        integrity_verified = true;
    }

    // Higher active receipts may reopen Codex only after the full immutable
    // tree has been restored and independently verified.
    if !integrity_verified {
        if let Err(error) = timed_integrity("restored", || verify_runtime_bundle_integrity(&observed_bundle_root)) {
            let status = revocation_restricted_status(
                &observation,
                &fingerprint,
                signed,
                "local_invalid",
                revocation_state_version,
                false,
                format!("U 盘载荷恢复后未通过完整校验，Codex 已锁定：{error}"),
            );
            return finish_restricted_start(status);
        }
    }

    let startup_plan = startup_guard_plan(signed_required(), signed);
    if !startup_plan.establish_lease {
        debug_assert!(!startup_plan.prepare_or_start_helper);
        debug_assert!(startup_plan.clear_current_lease);
        debug_assert!(startup_plan.preserve_current_manager);
        let mut status = base_status("mismatch", "not-running");
        status.removable = true;
        status.drive_root = observation.drive_root;
        status.bundle_path = Some(observation.bundle_path);
        status.bundle_relative_path = Some(fingerprint.bundle_relative_path);
        status.signed = signed;
        status.signature_state = "unsigned-development".to_string();
        status.codex_allowed = startup_plan.codex_allowed;
        status.codex_block_reason = Some(
            "usb_license_unsigned：SignedRequired 下未签名许可证不能建立租约或执行 Codex 操作"
                .to_string(),
        );
        status.message =
            "正式 USB 包许可证未签名，未创建租约或启动看门狗；管理器保持受限".to_string();

        return finish_restricted_start(status);
    }

    let lease = UsbLease {
        schema_version: LEASE_SCHEMA_VERSION,
        product: PRODUCT_ID.to_string(),
        lease_id: Uuid::new_v4().to_string(),
        bundle_path: observation.bundle_path.clone(),
        fingerprint: license.fingerprint.clone(),
        installation_id: Some(license.installation_id.clone()),
        key_id: license.key_id.clone(),
        license_digest: Some(license_digest(&observed_bundle_root)?),
        owner_pid: std::process::id(),
        managed_processes: vec![ManagedProcess {
            pid: std::process::id(),
            role: "manager".to_string(),
            executable: Some(executable.to_string_lossy().into_owned()),
            started_at_ms: now_ms(),
        }],
        issued_at: now_ms().to_string(),
    };
    // Refresh the local helper before creating the new lease. A stale helper
    // must never see and retain a newly-issued lease while we are trying to
    // replace its executable.
    // This stop is also required when the helper binary bytes are unchanged:
    // a previous manager instance may still own the lock and otherwise cause
    // the new manager to publish a false `running` status.
    let started = std::time::Instant::now();
    stop_previous_guard_for_refresh()?;
    let local_binary = ensure_local_guard_binary(&executable, verified_manager_digest)?;
    write_lease(&lease)?;
    let lease_file = lease_path()?;
    let spawn_result = spawn_guard(&local_binary, &lease_file);
    // `spawn()` only means Windows accepted process creation. Do not publish
    // an actionable status until the detached helper has acquired the lock;
    // otherwise the first click can race the helper and fail at the backend
    // lease gate even though the USB signature is valid.
    let helper_ready = spawn_result.is_ok() && wait_for_guard_helper_ready();
    log::info!("USB check stage=watchdog pid={} ready={} elapsed_ms={}",
        std::process::id(), helper_ready, started.elapsed().as_millis());
    let mut status = base_status(
        "authorized",
        if helper_ready {
            "running"
        } else {
            "not-running"
        },
    );
    status.removable = true;
    status.drive_root = observation.drive_root;
    status.bundle_path = Some(observation.bundle_path);
    status.bundle_relative_path = Some(license.fingerprint.bundle_relative_path);
    status.signed = signed;
    status.signature_state = if signed {
        "valid".to_string()
    } else {
        "unsigned-development".to_string()
    };
    status.revocation_state = revocation_state;
    status.revocation_state_version = revocation_state_version;
    status.reinstall_allowed = false;
    status.codex_allowed = helper_ready && signed;
    status.codex_block_reason = (!status.codex_allowed).then(|| {
        if !signed {
            "未签名开发许可证不能执行 Codex 操作".to_string()
        } else if spawn_result.is_err() {
            "USB 看门狗未能启动".to_string()
        } else {
            "usb_watchdog_not_ready：看门狗进程未在启动窗口内登记活动锁，请稍后重试".to_string()
        }
    });
    status.managed_processes = lease.managed_processes;
    status.message = if signed && helper_ready {
        "U 盘已验证，签名许可证有效".to_string()
    } else if signed {
        "U 盘已验证，但看门狗尚未就绪，请稍后重试".to_string()
    } else if helper_ready {
        "U 盘已验证（开发许可证未签名），看门狗运行中".to_string()
    } else {
        "U 盘已验证（开发许可证未签名），但看门狗尚未就绪，请稍后重试".to_string()
    };
    if let Err(error) = spawn_result {
        status.message = format!("{}；{error}", status.message);
    }
    write_status(&status)?;
    Ok(status)
}

#[cfg(not(target_os = "windows"))]
pub fn start_for_manager() -> Result<UsbGuardStatus, AppError> {
    set_startup_integrity_pending(false);
    let status = disabled_status();
    let _ = write_status(&status);
    Ok(status)
}

#[cfg(windows)]
pub(super) fn claude_session_lease(identity: &str) -> Result<Uuid, AppError> {
    read_lease().filter(|lease| lease.owner_pid == std::process::id() && lease.license_digest.as_deref() == Some(identity))
        .and_then(|lease| Uuid::parse_str(&lease.lease_id).ok()).ok_or_else(|| engine("Claude 当前 U 盘租约已结束。"))
}

#[cfg(windows)]
impl SignedUsbAuthorization {
    pub(super) fn codex_job(&self) -> Result<std::sync::Arc<std::os::windows::io::OwnedHandle>, AppError> {
        super::claude_session::codex_job(self.lease_id.ok_or_else(|| engine("当前操作没有启动租约"))?)
            .map_err(|e| engine(format!("无法为受管 Codex 建立进程组：{e}")))
    }
}

pub fn stop_for_manager() {
    #[cfg(windows)]
    super::claude_session::release();
    stop_revocation_cleanup_retry_worker();
    stop_pending_revocation_retry_worker();
    remove_lease();
    let mut status = base_status("stopped", "not-running");
    status.message = status_message("stopped");
    let _ = write_status(&status);
}

pub fn stop_and_uninstall() -> Vec<String> {
    #[cfg(windows)]
    if let Some(lease) = read_lease().filter(|l| l.owner_pid == std::process::id()) {
        super::claude_session::stop_lease(&lease.lease_id);
    }
    stop_for_manager();
    let mut notes = Vec::new();
    if let Ok(dir) = local_guard_dir() {
        if let Err(error) = codex_win_engine::validate_cleanup_path(&dir) {
            notes.push(format!("本地 U 盘看门狗目录清理失败：{error}"));
            return notes;
        }
        // The helper may be between its one-second polling ticks after the
        // lease is removed.  Give it a few seconds to observe the clean stop
        // before declaring the local executable locked.
        for attempt in 0..12 {
            match fs::remove_dir_all(&dir) {
                Ok(()) => {
                    notes.push(format!("已删除本地 U 盘看门狗目录：{}", dir.display()));
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(_error) if attempt < 11 => std::thread::sleep(Duration::from_millis(250)),
                Err(error) => notes.push(format!("本地 U 盘看门狗目录清理失败：{error}")),
            }
        }
    }
    notes
}

/// Headless entry point used by the copied local helper.  It deliberately
/// keeps the lease under the user profile so deleting/copying the USB tree
/// cannot create a second valid lease.
#[cfg(not(target_os = "windows"))]
pub fn run_guard_cli() {}

#[cfg(target_os = "windows")]
#[derive(Debug)]
enum WatchdogFailure {
    Missing,
    Unverified(AppError),
    Rejected(AppError),
}

#[cfg(target_os = "windows")]
impl WatchdogFailure {
    fn terminal_status(&self, expired: bool) -> Option<&'static str> {
        match self {
            Self::Rejected(_) => Some("mismatch"),
            Self::Missing if expired => Some("missing"),
            Self::Unverified(_) if expired => Some("stopped"),
            _ => None,
        }
    }

    fn reason(&self) -> String {
        match self {
            Self::Missing => "未找到可验证的授权 U 盘".to_string(),
            Self::Unverified(error) => format!("暂时无法复核授权 U 盘：{error}"),
            Self::Rejected(error) => format!("USB 许可证现场复核失败：{error}"),
        }
    }
}

#[cfg(target_os = "windows")]
fn check_watchdog_license(
    lease: &UsbLease,
    observation: &UsbObservation,
) -> Result<bool, WatchdogFailure> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;

    let bundle = Path::new(&observation.bundle_path);
    let bytes = fs::read(license_path(bundle)).map_err(|error| {
        // Windows can report a missing parent path after a volume disappears.
        // Only an explicit missing file is a license rejection.
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            WatchdogFailure::Rejected(engine("USB 看门狗发现许可证缺失"))
        } else {
            WatchdogFailure::Unverified(engine(format!("读取许可证失败: {error}")))
        }
    })?;
    let verify = || {
        let license = decode_usb_license(&bytes)?;
        validate_lease_observation(lease, observation, lease.owner_pid)?;
        let signed = validate_license(
            &license,
            observation
                .fingerprint
                .as_ref()
                .ok_or_else(|| engine("USB 看门狗发现物理指纹缺失"))?,
        )?;
        if signed_required() && !signed {
            return Err(engine("USB 看门狗发现未签名许可证"));
        }
        if signed
            && (lease.installation_id.is_none()
                || lease.key_id.is_none()
                || lease.license_digest.is_none())
        {
            return Err(engine("USB 看门狗发现租约缺少签名授权快照"));
        }
        validate_lease_license_snapshot(lease, &license, || Ok(license_digest_from_bytes(&bytes)))?;
        Ok(signed)
    };
    verify().map_err(WatchdogFailure::Rejected)
}

#[cfg(target_os = "windows")]
pub fn run_guard_cli() {
    let args = std::env::args().collect::<Vec<_>>();
    let lease_override = args
        .windows(2)
        .find(|pair| pair[0] == "--lease-file")
        .map(|pair| PathBuf::from(&pair[1]));
    let Some(lease_file) = lease_override.or_else(|| lease_path().ok()) else {
        return;
    };
    let Ok(lock) = acquire_guard_lock() else {
        return;
    };
    let _lock = lock;
    let status_file = status_path().unwrap_or_else(|_| lease_file.with_file_name(STATUS_FILE_NAME));
    let started = std::time::Instant::now();
    let mut unverified_since_ms = None;
    let mut last_bundle = None::<String>;
    let mut verified_codex = Vec::new();
    let mut verified_lease_id = String::new();
    let mut last_readable_lease = None;
    loop {
        let mut lease = match read_json::<UsbLease>(&lease_file) {
            Some(lease) => {
                last_readable_lease = Some(lease.clone());
                lease
            }
            None if matches!(lease_file.try_exists(), Ok(false))
                && matches!(atomic_file::backup_path(&lease_file).try_exists(), Ok(false)) => break,
            None => match &last_readable_lease {
                Some(previous) => previous.clone(),
                None => {
                    std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
                    continue;
                }
            },
        };
        if lease.schema_version != LEASE_SCHEMA_VERSION || lease.product != PRODUCT_ID {
            break;
        }
        if verified_lease_id != lease.lease_id {
            verified_codex.clear();
            unverified_since_ms = None;
            last_bundle = None;
            verified_lease_id.clone_from(&lease.lease_id);
        }
        let last_drive = normalize_drive_root(last_bundle.as_deref().unwrap_or(&lease.bundle_path));
        let checked = scan_removable_with_error(&lease.fingerprint, last_drive.as_deref())
            .map_err(WatchdogFailure::Unverified)
            .and_then(|observation| {
                let observation = observation.ok_or(WatchdogFailure::Missing)?;
                last_bundle = Some(observation.bundle_path.clone());
                check_watchdog_license(&lease, &observation).map(|signed| (observation, signed))
            });
        let now = now_ms();
        let monotonic_now = started.elapsed().as_millis() as u64;
        let decision = next_disconnect_state(
            unverified_since_ms,
            checked.is_ok(),
            monotonic_now,
            DISCONNECT_GRACE_MS,
        );
        unverified_since_ms = decision.missing_since_ms;
        let checked = checked.and_then(|verified| {
            if decision.expired {
                Err(WatchdogFailure::Unverified(engine("原会话的 U 盘重新验证期限已到")))
            } else {
                Ok(verified)
            }
        });
        let (mut status, terminal) = match checked {
            Ok((observation, signed)) => {
                // Keep the exact verified OS process object while the USB is
                // readable. Shutdown must still work after its image and
                // manifest can no longer be opened through the drive letter.
                retain_verified_usb_codex_processes(
                    Path::new(&observation.bundle_path),
                    &lease.managed_processes,
                    &mut verified_codex,
                );
                let mut status = base_status("authorized", "running");
                status.removable = true;
                status.drive_root = observation.drive_root;
                status.signed = signed;
                status.signature_state =
                    if signed { "valid" } else { "unsigned-development" }.to_string();
                status.codex_allowed = signed;
                status.codex_block_reason =
                    (!signed).then(|| "未签名开发许可证不能执行 Codex 操作".to_string());
                (status, None)
            }
            Err(failure) => {
                let terminal_status = failure.terminal_status(decision.expired);
                let mut status = base_status(terminal_status.unwrap_or("grace"), "running");
                match &failure {
                    WatchdogFailure::Rejected(_) => {
                        status.removable = true;
                        status.signature_state = "invalid".to_string();
                    }
                    WatchdogFailure::Unverified(_) => status.signature_state = "unknown".to_string(),
                    WatchdogFailure::Missing => {}
                }
                if !matches!(&failure, WatchdogFailure::Missing) {
                    status.drive_root =
                        last_bundle.as_deref().and_then(normalize_drive_root).or(last_drive);
                }
                status.missing_since_ms = decision
                    .missing_since_ms
                    .map(|since| now.saturating_sub(monotonic_now - since));
                if !matches!(&failure, WatchdogFailure::Rejected(_)) {
                    status.countdown_seconds = decision.countdown_seconds;
                }
                let reason = failure.reason();
                status.codex_block_reason = Some(reason.clone());
                status.message = if terminal_status.is_some() {
                    format!("{reason}，正在停止受保护进程")
                } else {
                    format!("{reason}，正在重新检查")
                };
                (status, terminal_status.map(|_| failure))
            }
        };
        status.last_checked_at_ms = now;
        status.bundle_path = Some(last_bundle.as_deref().unwrap_or(&lease.bundle_path).to_string());
        status.bundle_relative_path = Some(lease.fingerprint.bundle_relative_path.clone());
        status.managed_processes = lease.managed_processes.clone();
        let _ = write_json_atomic(&status_file, &status);
        if let Some(failure) = terminal {
            // Once the grace period expires, finish revoking this lease even if
            // the device reappears during asynchronous Windows job teardown.
            super::claude_session::stop_lease(&lease.lease_id);
            if !matches!(&failure, WatchdogFailure::Missing) {
                let owner_pid = lease.owner_pid;
                lease.managed_processes
                    .retain(|process| process.pid != owner_pid && process.role != "manager");
            }
            let terminated = terminate_managed_processes_with_verified_codex(&lease, &verified_codex);
            loop {
                use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
                // A Codex already running before the job-based launcher can still be
                // registered. Confirm its original handle, even after the drive is gone.
                verified_codex.retain(|(entry, handle)| {
                    if unsafe { WaitForSingleObject(handle.0, 0) } == WAIT_OBJECT_0 { return false; }
                    !terminate_verified_usb_codex_process(handle, entry.pid)
                });
                if super::claude_session::stop_lease(&lease.lease_id) && verified_codex.is_empty() { break; }
                status.message = format!("{}，正在确认受管 Codex 和 Claude 退出", failure.reason());
                status.last_checked_at_ms = now_ms();
                let _ = write_json_atomic(&status_file, &status);
                std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
                if let Some(next) = read_json::<UsbLease>(&lease_file) {
                    if next.lease_id != lease.lease_id { return; }
                }
            }
            status.watchdog = "not-running".into();
            status.message = format!("{}；受管桌面进程组已退出（另处理 {terminated} 个已登记进程）", failure.reason());
            let _ = write_json_atomic(&status_file, &status);
            let _ = fs::remove_file(&lease_file);
            let _ = fs::remove_file(atomic_file::backup_path(&lease_file));
            break;
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }
}

#[cfg(target_os = "windows")]
fn acquire_guard_lock() -> Result<File, AppError> {
    let path = lock_path()?;
    acquire_guard_lock_at(&path, &local_guard_dir()?.join(GUARD_EXE_NAME))
}

#[cfg(target_os = "windows")]
fn acquire_guard_lock_at(path: &Path, expected_exe: &Path) -> Result<File, AppError> {
    if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(path) {
        file.write_all(std::process::id().to_string().as_bytes())
            .map_err(|error| engine(format!("写入看门狗锁失败: {error}")))?;
        file.flush()
            .map_err(|error| engine(format!("刷新看门狗锁失败: {error}")))?;
        return Ok(file);
    }
    // Both manager refresh and helper acquisition use the same image identity.
    if !guard_lock_owner_is_live(path, expected_exe)? {
        fs::remove_file(path).map_err(|error| engine(format!("清理旧版看门狗锁失败: {error}")))?;
        log::info!("USB guard stale lock reclaimed before helper acquisition");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| engine(format!("获取看门狗锁失败: {error}")))?;
        file.write_all(std::process::id().to_string().as_bytes())
            .map_err(|error| engine(format!("写入看门狗锁失败: {error}")))?;
        file.flush()
            .map_err(|error| engine(format!("刷新看门狗锁失败: {error}")))?;
        return Ok(file);
    }
    Err(engine("已有看门狗实例运行"))
}

#[cfg(not(target_os = "windows"))]
fn acquire_guard_lock() -> Result<File, AppError> {
    Err(AppError::UnsupportedPlatform)
}

pub fn guard_requested() -> bool {
    std::env::args().any(|arg| arg == GUARD_ARG)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_proof_requires_the_same_medium_and_whole_license() {
        let fp = UsbFingerprint {volume_serial: 9, anchor_sha256: "a".repeat(64),
            bundle_relative_path: "release".into(), anchor_schema: ANCHOR_SCHEMA_V3};
        let mut license = new_unsigned_license(fp.clone());
        let proof = PreflightLicense(license.clone());
        assert!(proof.matches(&license, &fp));
        let mut other = fp.clone();
        other.volume_serial += 1;
        assert!(!proof.matches(&license, &other));
        license.installation_id.push('x');
        assert!(!proof.matches(&license, &fp));
    }

    #[cfg(windows)]
    #[test]
    fn open_on_a_new_host_with_portable_codex_does_not_require_install_history() {
        let root = std::env::temp_dir().join(format!("usb-moved-open-{}", Uuid::new_v4()));
        let local = root.join("new-host");
        fs::create_dir_all(&local).unwrap();
        assert_eq!(manager_open_full_check_reason(&root, Some(&local)), None);
        fs::create_dir_all(usb_codex_root(&root)).unwrap();
        assert_eq!(manager_open_full_check_reason(&root, Some(&local)), None);
        assert_eq!(manager_open_full_check_reason(&root, None), Some("full_local_dir_unavailable"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn bound_manager_stays_bound_when_its_layout_disappears() {
        let root = std::env::temp_dir().join(format!("usb-layout-{}", Uuid::new_v4()));
        let executable = root.join("CodexAppManager.exe");
        let seen = AtomicBool::new(false);
        let probe = || bundle_root_for_executable(&executable).is_some();
        assert!(!usb_layout_seen(&seen, probe));
        fs::create_dir_all(root.join("payload")).unwrap();
        fs::write(root.join("manifest.json"), b"{}").unwrap();
        assert!(usb_layout_seen(&seen, probe));
        fs::remove_dir_all(&root).unwrap();
        assert!(!probe());
        assert!(usb_layout_seen(&seen, || panic!("reopening the volume is redundant")));
    }

    #[cfg(windows)]
    #[test]
    fn pending_or_unreadable_recovery_state_keeps_full_verification_on_open() {
        let root = std::env::temp_dir().join(format!("usb-first-open-{}", Uuid::new_v4()));
        let local = root.join("local");
        fs::create_dir_all(&local).unwrap();
        let reason = || manager_open_full_check_reason(&root, Some(&local));
        for (journal, expected) in [
            (local.join("install-transactions"), "full_install_transaction"),
            (local.join("msix-policy-transactions"), "full_policy_transaction"),
            (root.join(".staging"), "full_update_staging"),
            (root.join("apps/.codex-app-manager-staging"), "full_portable_staging"),
        ] {
            fs::create_dir_all(&journal).unwrap();
            let item = journal.join("pending");
            fs::write(&item, b"pending").unwrap();
            assert_eq!(reason(), Some(expected));
            fs::remove_file(item).unwrap();
            assert_eq!(reason(), None);
            fs::remove_dir(&journal).unwrap();
            fs::write(&journal, b"not a directory").unwrap();
            assert_eq!(reason(), Some(expected));
            fs::remove_file(journal).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn one_native_snapshot_finds_current_process_without_duplicate_names() {
        let exe = std::env::current_exe().unwrap();
        let image = exe.file_name().unwrap().to_str().unwrap();
        let start = std::time::Instant::now();
        let pids = snapshot_usb_process_names(&[image, image, "nonexistent-usb-fixture.exe"]).unwrap();
        assert_eq!(
            pids.iter()
                .filter(|&&pid| pid == std::process::id())
                .count(),
            1
        );
        println!("native Windows process snapshot: {:?}", start.elapsed());
    }

    #[test]
    fn startup_failure_is_terminal_and_successful_restart_clears_it() {
        let mut state = StartupIntegrity::Pending;
        assert_eq!(state.visible_status().unwrap().status, "starting");
        state.finish(&Err(engine("guard lock owner query denied")));
        let failed = state.visible_status().unwrap();
        assert_eq!(failed.status, "initialization-failed");
        assert!(failed.message.contains("guard lock owner query denied"));
        assert!(!failed.codex_allowed && !failed.signed && !failed.reinstall_allowed);
        assert_eq!(failed.watchdog, "not-running");
        assert!(!authorization_may_still_settle(&failed));
        // The terminal in-memory result precedes any old authorized disk snapshot.
        assert!(!matches!(state, StartupIntegrity::Pending));
        state.finish(&Ok(base_status("authorized", "running")));
        assert!(state.visible_status().is_none());
    }

    #[cfg(windows)]
    struct GuardLockTestChild(std::process::Child);

    #[cfg(windows)]
    impl Drop for GuardLockTestChild {
        fn drop(&mut self) {
            // Only the child created by this test; never a PID read from a lock.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(windows)]
    #[test]
    fn guard_lock_reused_by_unrelated_process_is_reclaimed_without_termination() {
        let root = std::env::temp_dir().join(format!("codex-guard-reused-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let lock_path = root.join(LOCK_FILE_NAME);
        let expected = root.join(GUARD_EXE_NAME);
        let mut child = GuardLockTestChild(Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 60"])
            .creation_flags(CREATE_NO_WINDOW).spawn().unwrap());
        let pid = child.0.id().to_string();
        fs::write(&lock_path, &pid).unwrap();
        assert!(!guard_lock_owner_is_live(&lock_path, &expected).unwrap());
        wait_for_guard_lock_release(&lock_path, &expected).unwrap();
        assert!(!lock_path.exists());
        assert!(child.0.try_wait().unwrap().is_none());
        fs::write(&lock_path, &pid).unwrap();
        let lock = acquire_guard_lock_at(&lock_path, &expected).unwrap();
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), std::process::id().to_string());
        assert!(child.0.try_wait().unwrap().is_none());
        drop(lock);
        drop(child);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "child process fixture; launched by guard_lock_live_owner_is_preserved"]
    fn guard_lock_child() {
        let root = PathBuf::from(std::env::var_os("CODEX_GUARD_LOCK_TEST_DIR").expect("test directory"));
        let _lock = acquire_guard_lock_at(&root.join(LOCK_FILE_NAME), &std::env::current_exe().unwrap()).unwrap();
        fs::write(root.join("ready"), "ready").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !root.join("release").exists() {
            assert!(std::time::Instant::now() < deadline, "parent did not release test helper");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    #[test]
    fn guard_lock_live_owner_is_preserved_then_reclaimed_after_exit() {
        let root = std::env::temp_dir().join(format!("codex-guard-live-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let expected = root.join(GUARD_EXE_NAME);
        fs::copy(std::env::current_exe().unwrap(), &expected).unwrap();
        let mut child = GuardLockTestChild(Command::new(&expected)
            .args(["--exact", "app::usb_guard::tests::guard_lock_child", "--ignored"])
            .env("CODEX_GUARD_LOCK_TEST_DIR", &root)
            .creation_flags(CREATE_NO_WINDOW).spawn().unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !root.join("ready").exists() {
            assert!(child.0.try_wait().unwrap().is_none(), "test helper exited before acquiring lock");
            assert!(std::time::Instant::now() < deadline, "test helper did not acquire lock");
            std::thread::sleep(Duration::from_millis(20));
        }
        let path = root.join(LOCK_FILE_NAME);
        let original = fs::read(&path).unwrap();
        assert!(guard_lock_owner_is_live(&path, &expected).unwrap());
        // Even the same image name in a different directory is not the owner.
        assert!(!guard_lock_owner_is_live(&path, &root.join("other").join(GUARD_EXE_NAME)).unwrap());
        assert!(wait_for_guard_lock_release(&path, &expected).unwrap_err().to_string().contains("5 秒"));
        assert!(acquire_guard_lock_at(&path, &expected).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(child.0.try_wait().unwrap().is_none());
        fs::write(root.join("release"), "release").unwrap();
        assert!(child.0.wait().unwrap().success());
        assert!(!guard_lock_owner_is_live(&path, &expected).unwrap());
        wait_for_guard_lock_release(&path, &expected).unwrap();
        let lock = acquire_guard_lock_at(&path, &expected).unwrap();
        drop(lock);
        drop(child);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn guard_lock_unknown_owner_is_reported_without_reclaiming() {
        let root = std::env::temp_dir().join(format!("codex-guard-unknown-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join(LOCK_FILE_NAME);
        let expected = root.join(GUARD_EXE_NAME);
        fs::write(&path, "unreadable-owner").unwrap();
        assert!(wait_for_guard_lock_release(&path, &expected).is_err());
        assert!(acquire_guard_lock_at(&path, &expected).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "unreadable-owner");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn guard_artifacts_and_state_directory_use_the_diagnostic_namespace_only_in_diagnostic_builds()
    {
        #[cfg(feature = "usb-cdp-diagnostic")]
        {
            assert_eq!(GUARD_ARG, "--codex-usb-cdp-guard");
            assert_eq!(GUARD_EXE_NAME, "CodexUsbCdpGuard.exe");
            assert_eq!(GUARD_DIR_NAME, "CodexUsbCdpDiagnosticGuard");
        }
        #[cfg(not(feature = "usb-cdp-diagnostic"))]
        {
            assert_eq!(GUARD_ARG, "--codex-usb-guard");
            assert_eq!(GUARD_EXE_NAME, "CodexUsbGuard.exe");
            assert_eq!(GUARD_DIR_NAME, "CodexUsbGuard");
        }
    }

    #[cfg(feature = "usb-cdp-diagnostic")]
    #[test]
    fn diagnostic_codex_home_requires_an_explicit_existing_absolute_directory() {
        let root = std::env::temp_dir().join(format!("codex-cdp-home-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let explicit = super::validate_diagnostic_codex_home(Some(root.clone())).unwrap();
        assert_eq!(explicit, root.canonicalize().unwrap());
        assert!(super::validate_diagnostic_codex_home(None).is_err());
        assert!(
            super::validate_diagnostic_codex_home(Some(PathBuf::from("relative-codex-home")))
                .is_err()
        );
        assert!(super::validate_diagnostic_codex_home(Some(root.join("missing"))).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    use base64::engine::general_purpose::STANDARD as B64;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn startup_preflight_restricted_ui_never_counts_as_ready() {
        let blocked = StartupPreflight::AuthorizationBlocked {
            reason: "usb_license_missing".to_string(),
        };
        assert!(blocked.is_authorization_blocked());
        assert_eq!(blocked.reason(), Some("usb_license_missing"));
        let pending = StartupPreflight::IntegrityPending {
            reason: "bundle scan deferred".to_string(),
        };
        assert!(!pending.is_authorization_blocked());
        assert!(pending.is_integrity_pending());
        assert_eq!(pending.reason(), Some("bundle scan deferred"));
        assert!(!StartupPreflight::Ready.is_authorization_blocked());
        assert!(!StartupPreflight::Ready.is_integrity_pending());
        assert_eq!(StartupPreflight::Ready.reason(), None);
    }

    #[cfg(windows)]
    #[test]
    fn pending_revocation_worker_cancel_is_joined_before_stop_returns() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let (cancel, receiver) = std::sync::mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        let join = std::thread::spawn(move || {
            let _ = receiver.recv();
            worker_finished.store(true, Ordering::SeqCst);
        });
        {
            let mut slot = PENDING_REVOCATION_RETRY_WORKER
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            assert!(slot.is_none(), "test must own the sole retry worker");
            *slot = Some(PendingRevocationRetryWorker { cancel, join });
        }

        stop_pending_revocation_retry_worker();

        assert!(finished.load(Ordering::SeqCst));
        assert!(PENDING_REVOCATION_RETRY_WORKER
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_none());
    }

    #[cfg(windows)]
    static CLEANUP_RETRY_WORKER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(windows)]
    fn cleanup_retry_test_identity() -> RevocationCleanupRetryIdentity {
        let fingerprint = UsbFingerprint {
            volume_serial: 19,
            anchor_sha256: "ab".repeat(32),
            bundle_relative_path: "codexusb".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V3,
        };
        RevocationCleanupRetryIdentity {
            observation: UsbObservation {
                removable: true,
                drive_root: Some(r"F:\".to_string()),
                bundle_path: r"F:\CodexUSB".to_string(),
                fingerprint: Some(fingerprint.clone()),
            },
            canonical_bundle_path: PathBuf::from(r"F:\CodexUSB"),
            installation_id: "cleanup-retry-test".to_string(),
            license_signature_sha256: "cd".repeat(32),
            fingerprint,
            state_version: 8,
        }
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_retry_loop_retries_partial_then_stops_after_success() {
        let mut attempts = 0;
        run_cleanup_retry_loop_with(
            |_| false,
            || {
                attempts += 1;
                if attempts == 1 {
                    CleanupRetryOutcome::Retry {
                        phase: "partial",
                        detail: "first pass incomplete".to_string(),
                    }
                } else {
                    CleanupRetryOutcome::Complete
                }
            },
            |_, _, _| {},
        );
        assert_eq!(attempts, 2);
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_retry_worker_cancel_is_joined_before_stop_returns() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let _test_lock = CLEANUP_RETRY_WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (cancel, receiver) = std::sync::mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        let join = std::thread::spawn(move || {
            run_cleanup_retry_loop_with(
                |delay| match receiver.recv_timeout(delay) {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => true,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => false,
                },
                || CleanupRetryOutcome::Retry {
                    phase: "test",
                    detail: "cancelled".to_string(),
                },
                |_, _, _| {},
            );
            worker_finished.store(true, Ordering::SeqCst);
        });
        {
            let mut slot = REVOCATION_CLEANUP_RETRY_WORKER
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            assert!(
                slot.is_none(),
                "test must own the sole cleanup retry worker"
            );
            *slot = Some(RevocationCleanupRetryWorker {
                identity: cleanup_retry_test_identity(),
                cancel,
                join,
            });
        }

        stop_revocation_cleanup_retry_worker();

        assert!(finished.load(Ordering::SeqCst));
        assert!(REVOCATION_CLEANUP_RETRY_WORKER
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_none());
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_retry_never_deletes_after_active_decision() {
        let mut cleanup_called = false;
        let outcome = cleanup_for_verified_decision_with(
            &crate::app::usb_revocation::Decision::ActiveOnline { state_version: 10 },
            |_, _| {
                cleanup_called = true;
                CleanupRetryOutcome::Complete
            },
        );
        assert!(outcome.is_none());
        assert!(!cleanup_called);
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_retry_identity_mismatch_prevents_destructive_action() {
        let root = std::env::temp_dir().join(format!("cleanup-retry-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        let mut identity = cleanup_retry_test_identity();
        identity.canonical_bundle_path = canonical.clone();
        let mut license = new_unsigned_license(identity.fingerprint.clone());
        license.installation_id = format!("{}-changed", identity.installation_id);
        let observation = identity.observation.clone();
        let mut cleanup_called = false;

        if cleanup_retry_identity_matches(
            &identity,
            &observation,
            &canonical,
            &license,
            true,
            &identity.license_signature_sha256,
        ) {
            cleanup_called = true;
        }
        assert!(!cleanup_called);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn pending_revocation_blocks_codex_and_reinstall_gates_without_a_lease() {
        let installation_id = format!("guard-pending-{}", Uuid::new_v4());
        let fingerprint = UsbFingerprint {
            volume_serial: 7,
            anchor_sha256: "ab".repeat(32),
            bundle_relative_path: "CodexUSB".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V3,
        };
        crate::app::usb_revocation::set_test_pending_revocation(
            crate::app::usb_revocation::PendingRevocationIdentity {
                installation_id: installation_id.clone(),
                license_signature_sha256: "cd".repeat(32),
                fingerprint: fingerprint.clone(),
            },
            crate::app::usb_revocation::SignedEnvelope {
                payload_b64: "test".to_string(),
                signature_b64: "test".to_string(),
            },
            7,
        );

        assert!(require_signed_codex_bundle("pending-gate").is_err());
        assert!(require_signed_codex_reinstall_bundle("pending-reinstall").is_err());

        let observation = UsbObservation {
            removable: true,
            drive_root: Some("D:\\".to_string()),
            bundle_path: "D:\\CodexUSB".to_string(),
            fingerprint: Some(fingerprint.clone()),
        };
        let status = revocation_restricted_status(
            &observation,
            &fingerprint,
            true,
            "revocation_persist_pending",
            Some(7),
            false,
            "test pending state",
        );
        assert_eq!(status.status, "restricted");
        assert_eq!(status.watchdog, "not-running");
        assert!(!status.codex_allowed);
        assert!(!status.reinstall_allowed);
        crate::app::usb_revocation::clear_test_pending_revocation(&installation_id);
    }

    #[test]
    fn authorization_retry_only_covers_transient_startup_states() {
        let starting = base_status("starting", "not-running");
        assert!(authorization_may_still_settle(&starting));

        let published = base_status("authorized", "running");
        assert!(authorization_may_still_settle(&published));

        let mismatch = base_status("mismatch", "not-running");
        assert!(!authorization_may_still_settle(&mismatch));

        let stopped = base_status("authorized", "not-running");
        assert!(!authorization_may_still_settle(&stopped));
    }

    #[test]
    fn stale_authorized_status_is_masked_when_live_guard_evidence_is_missing() {
        let published = base_status("authorized", "running");
        let masked = mask_stale_authorized_status(published, true, false);
        assert_eq!(masked.status, "starting");
        assert_eq!(masked.watchdog, "not-running");
        assert!(!masked.codex_allowed);
        assert!(masked
            .codex_block_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("helper=false")));

        let live = base_status("authorized", "running");
        let unchanged = mask_stale_authorized_status(live.clone(), true, true);
        assert_eq!(unchanged, live);
    }

    #[test]
    fn bundle_policy_binding_rejects_missing_or_mismatched_policy() {
        let root = std::env::temp_dir().join(format!("codex-usb-policy-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let manifest = root.join("usb-manifest.json");

        fs::write(&manifest, br#"{"usbGuard":{"signing":{}}}"#).unwrap();
        let missing = validate_bundle_policy_binding(&root)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("usb_policy_missing"), "{missing}");

        let mismatched = if policy_name() == "SignedRequired" {
            "DevelopmentAutoEnroll"
        } else {
            "SignedRequired"
        };
        fs::write(
            &manifest,
            serde_json::to_vec(&serde_json::json!({
                "usbGuard": {"signing": {"policy": mismatched}}
            }))
            .unwrap(),
        )
        .unwrap();
        let mismatch = validate_bundle_policy_binding(&root)
            .unwrap_err()
            .to_string();
        assert!(mismatch.contains("usb_policy_mismatch"), "{mismatch}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bundle_policy_binding_accepts_the_manager_compile_policy() {
        let root = std::env::temp_dir().join(format!("codex-usb-policy-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("usb-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "usbGuard": {"signing": {"policy": policy_name()}}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(validate_bundle_policy_binding(&root).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn signed_required_unsigned_license_clears_lease_without_stopping_manager() {
        let plan = startup_guard_plan(true, false);
        assert_eq!(
            plan,
            StartupGuardPlan {
                establish_lease: false,
                prepare_or_start_helper: false,
                clear_current_lease: true,
                preserve_current_manager: true,
                codex_allowed: false,
            }
        );

        let development_plan = startup_guard_plan(false, false);
        assert!(development_plan.establish_lease);
        assert!(development_plan.prepare_or_start_helper);
        assert!(!development_plan.clear_current_lease);
        assert!(!development_plan.codex_allowed);
    }

    #[test]
    fn invalid_license_status_is_explicitly_blocked() {
        let mut status = base_status("mismatch", "not-running");
        mark_invalid_license(&mut status, "fingerprint mismatch".to_string());
        assert_eq!(status.signature_state, "invalid");
        assert_eq!(
            status.codex_block_reason.as_deref(),
            Some("fingerprint mismatch")
        );
        assert_eq!(status.message, "fingerprint mismatch");
        assert!(!status.codex_allowed);
    }

    #[test]
    fn signed_license_key_id_must_match_the_compile_time_active_key() {
        assert_eq!(
            active_key_binding_state(None, Some("arbitrary-key")),
            ActiveKeyBinding::MissingActiveKeyId
        );
        assert_eq!(
            active_key_binding_state(Some("active-key"), None),
            ActiveKeyBinding::MissingLicenseKeyId
        );
        assert_eq!(
            active_key_binding_state(Some("active-key"), Some("other-key")),
            ActiveKeyBinding::Mismatch
        );
        assert_eq!(
            active_key_binding_state(Some("active-key"), Some("active-key")),
            ActiveKeyBinding::Matched
        );
        assert_eq!(
            active_key_binding_state(Some("active key"), Some("active key")),
            ActiveKeyBinding::InvalidActiveKeyId
        );
        assert_eq!(
            active_key_binding_state(Some("active-key"), Some("other/key")),
            ActiveKeyBinding::InvalidLicenseKeyId
        );
    }

    #[test]
    fn normalizes_drive_roots_and_rejects_unc() {
        assert_eq!(normalize_drive_root("f:/"), Some("F:\\".to_string()));
        assert_eq!(
            normalize_drive_root("F:\\bundle\\setup.exe"),
            Some("F:\\".to_string())
        );
        assert_eq!(normalize_drive_root("\\\\server\\share"), None);
        assert_eq!(
            normalize_drive_root(r"\\?\c:\Users\someone\.codex"),
            Some("C:\\".to_string())
        );
        assert_eq!(
            normalize_drive_root(r"\\.\D:\portable\Codex"),
            Some("D:\\".to_string())
        );
        assert_eq!(normalize_drive_root(r"\\?\UNC\server\share"), None);
        assert_eq!(
            normalize_drive_root(r"\\?\Volume{11111111-1111-1111-1111-111111111111}\"),
            None
        );
        assert_eq!(normalize_drive_root("relative\\setup.exe"), None);
        assert_eq!(normalize_drive_root("D:relative\\setup.exe"), None);
    }

    #[test]
    fn normalizes_equivalent_bundle_path_spellings() {
        let expected = r"D:\usb-oneclick\payload";
        assert_eq!(normalize_bundle_path(expected).as_deref(), Some(expected));
        assert_eq!(
            normalize_bundle_path(r"d:\\usb-oneclick\.\payload\").as_deref(),
            Some(r"D:\usb-oneclick\payload")
        );
        assert_eq!(
            normalize_bundle_path(r"\\?\D:\usb-oneclick\payload").as_deref(),
            Some(expected)
        );
        assert_eq!(
            normalize_bundle_path(r"\\.\d:\usb-oneclick\payload").as_deref(),
            Some(expected)
        );
        assert_eq!(normalize_bundle_path(r"D:\usb\..\other"), None);
        assert_eq!(normalize_bundle_path(r"D:usb-oneclick"), None);
        assert_eq!(normalize_bundle_path(r"\\server\share\bundle"), None);
    }

    #[test]
    fn scanned_bundle_path_has_exactly_one_root_separator() {
        assert_eq!(
            bundle_path_on_drive(r"D:\", "usb-oneclick-v0.5.20-final").as_deref(),
            Some(r"D:\usb-oneclick-v0.5.20-final")
        );
        assert_eq!(
            bundle_path_on_drive(r"d:\", r"\usb-oneclick\payload").as_deref(),
            Some(r"D:\usb-oneclick\payload")
        );
        assert_eq!(bundle_path_on_drive(r"D:\", r"usb\..\other"), None);
    }

    #[test]
    fn relative_path_is_case_insensitive_but_rejects_escape() {
        assert_eq!(
            bundle_relative_path("F:\\Codex\\Setup", "f:\\"),
            Some("codex/setup".to_string())
        );
        assert_eq!(bundle_relative_path("F:\\..\\other", "F:\\"), None);
        assert_eq!(bundle_relative_path("G:\\Codex", "F:\\"), None);
    }

    #[cfg(windows)]
    #[test]
    fn install_account_check_rejects_license_replaced_after_authorization() {
        let root = std::env::temp_dir().join(format!("codex-install-binding-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let fingerprint = UsbFingerprint {
            volume_serial: 42,
            anchor_sha256: "a".repeat(64),
            bundle_relative_path: "codex".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        };
        let signing = SigningKey::from_bytes(&[17; 32]);
        let mut license = new_unsigned_license(fingerprint.clone());
        license.key_id = Some("install-test".to_string());
        license.signature = Some(B64.encode(signing.sign(&unsigned_license_payload(&license).unwrap()).to_bytes()));
        let bytes = serde_json::to_vec(&license).unwrap();
        let path = license_path(&root);
        fs::write(&path, &bytes).unwrap();
        let authorization = SignedUsbAuthorization {
            lease_id: None,
            codex_root: root.join("apps").join("Codex"),
            bundle_root: root.clone(),
            fingerprint,
            direct_entry_required: true,
            installation_id: license.installation_id.clone(),
            key_id: "install-test".to_string(),
            license_digest: license_digest_from_bytes(&bytes),
            checked_at_ms: 0,
        };
        with_test_license_public_key("install-test", &B64.encode(signing.verifying_key().to_bytes()), || {
            assert!(!install_account_binding_ready_for(&authorization).unwrap());
            fs::write(&path, serde_json::to_vec_pretty(&license).unwrap()).unwrap();
            assert!(install_account_binding_ready_for(&authorization).unwrap_err().to_string().contains("usb_toctou_changed"));
        });
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn fingerprint_allows_drive_letter_change_only() {
        let expected = UsbFingerprint {
            volume_serial: 42,
            anchor_sha256: "Aa".repeat(32),
            bundle_relative_path: "codex/setup".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        };
        let same = UsbFingerprint {
            volume_serial: 42,
            anchor_sha256: expected.anchor_sha256.to_uppercase(),
            bundle_relative_path: "CODEX/SETUP".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        };
        let copied = UsbFingerprint {
            volume_serial: 43,
            ..same.clone()
        };
        assert!(fingerprints_match(&expected, &same));
        assert!(!fingerprints_match(&expected, &copied));
        assert!(!fingerprints_match(
            &expected,
            &UsbFingerprint {
                anchor_schema: ANCHOR_SCHEMA_V2,
                ..same
            }
        ));
    }

    #[test]
    fn lease_authorization_uses_fingerprint_not_full_path_text() {
        let fingerprint = UsbFingerprint {
            volume_serial: 42,
            anchor_sha256: "a".repeat(64),
            bundle_relative_path: "usb-oneclick-v0.5.20-final".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        };
        let lease = UsbLease {
            schema_version: LEASE_SCHEMA_VERSION,
            product: PRODUCT_ID.to_string(),
            lease_id: "lease".to_string(),
            bundle_path: r"D:\usb-oneclick-v0.5.20-final".to_string(),
            fingerprint: fingerprint.clone(),
            installation_id: None,
            key_id: None,
            license_digest: None,
            owner_pid: 77,
            managed_processes: Vec::new(),
            issued_at: "now".to_string(),
        };
        let same_object_different_text = UsbObservation {
            removable: true,
            drive_root: Some(r"D:\".to_string()),
            bundle_path: r"D:\\usb-oneclick-v0.5.20-final".to_string(),
            fingerprint: Some(UsbFingerprint {
                anchor_sha256: fingerprint.anchor_sha256.to_uppercase(),
                ..fingerprint.clone()
            }),
        };
        assert!(validate_lease_observation(&lease, &same_object_different_text, 77).is_ok());

        let mut wrong_folder = same_object_different_text.clone();
        wrong_folder
            .fingerprint
            .as_mut()
            .unwrap()
            .bundle_relative_path = "copied-folder".to_string();
        let error = validate_lease_observation(&lease, &wrong_folder, 77).unwrap_err();
        let detail = error.to_string();
        assert!(detail.contains("currentRelative=copied-folder"));
        assert!(detail.contains("leaseRelative=usb-oneclick-v0.5.20-final"));
        assert!(validate_lease_observation(&lease, &same_object_different_text, 78).is_err());
    }

    #[test]
    fn disconnect_state_has_sixty_second_boundary() {
        let start = 10_000;
        let grace = next_disconnect_state(None, false, start, DISCONNECT_GRACE_MS);
        assert_eq!(grace.countdown_seconds, Some(60));
        assert!(!grace.expired);
        let grace_late = next_disconnect_state(
            grace.missing_since_ms,
            false,
            start + 59_999,
            DISCONNECT_GRACE_MS,
        );
        assert_eq!(grace_late.countdown_seconds, Some(1));
        assert!(!grace_late.expired);
        let expired = next_disconnect_state(
            grace.missing_since_ms,
            false,
            start + 60_000,
            DISCONNECT_GRACE_MS,
        );
        assert!(expired.expired);
        assert_eq!(expired.countdown_seconds, Some(0));
        assert!(next_disconnect_state(grace.missing_since_ms, true, start + 60_000, DISCONNECT_GRACE_MS).expired);
        assert_eq!(
            next_disconnect_state(grace.missing_since_ms, true, start + 59_999, DISCONNECT_GRACE_MS)
                .missing_since_ms,
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn watchdog_distinguishes_unreadable_volume_from_missing_or_reassigned_drive() {
        use windows_sys::Win32::System::WindowsProgramming::{
            DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_REMOVABLE,
        };

        let fingerprint = UsbFingerprint {
            volume_serial: 7,
            anchor_sha256: "b".repeat(64),
            bundle_relative_path: "codex".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        };
        let bit = |letter: u8| 1_u32 << (letter - b'A');
        let observe = |path: &Path| {
            let root = normalize_drive_root(&path.to_string_lossy()).unwrap();
            Ok(UsbObservation {
                removable: true,
                drive_root: Some(root),
                bundle_path: path.to_string_lossy().into_owned(),
                fingerprint: Some(fingerprint.clone()),
            })
        };
        let old_drive = Some(r"F:\");

        let failed = scan_mounted_removable(
            bit(b'F'),
            &fingerprint,
            old_drive,
            |_| DRIVE_REMOVABLE,
            |_| Err(engine("读取 U 盘卷序列号失败: os error 21")),
        )
        .unwrap_err();
        assert!(failed.to_string().contains("os error 21"));
        assert!(scan_mounted_removable(
            bit(b'F'),
            &fingerprint,
            old_drive,
            |_| DRIVE_NO_ROOT_DIR,
            |_| panic!("drive without a root should not be read"),
        )
        .is_err());
        assert!(scan_mounted_removable(
            bit(b'C'),
            &fingerprint,
            old_drive,
            |_| DRIVE_FIXED,
            |_| panic!("fixed drive should not be read"),
        )
        .unwrap()
        .is_none());
        let moved = scan_mounted_removable(
            bit(b'F') | bit(b'G'),
            &fingerprint,
            old_drive,
            |root| {
                if Some(root) == old_drive {
                    DRIVE_NO_ROOT_DIR
                } else {
                    DRIVE_REMOVABLE
                }
            },
            observe,
        )
        .unwrap()
        .unwrap();
        assert_eq!(moved.drive_root.as_deref(), Some(r"G:\"));
        assert!(scan_mounted_removable(
            bit(b'F') | bit(b'G'),
            &fingerprint,
            old_drive,
            |_| DRIVE_REMOVABLE,
            observe,
        )
        .is_err());
    }

    #[cfg(windows)]
    #[test]
    fn watchdog_license_sharing_violation_uses_bounded_grace() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = std::env::temp_dir().join(format!("codex-watchdog-license-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let path = license_path(&root);
        let fingerprint = UsbFingerprint {
            volume_serial: 7,
            anchor_sha256: "b".repeat(64),
            bundle_relative_path: "codex".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        };
        let signing = SigningKey::from_bytes(&[11; 32]);
        let mut license = new_unsigned_license(fingerprint.clone());
        license.key_id = Some("watchdog-test".to_string());
        let payload = unsigned_license_payload(&license).unwrap();
        license.signature = Some(B64.encode(signing.sign(&payload).to_bytes()));
        let bytes = serde_json::to_vec(&license).unwrap();
        fs::write(&path, &bytes).unwrap();
        let observation = UsbObservation {
            removable: true,
            drive_root: None,
            bundle_path: root.to_string_lossy().into_owned(),
            fingerprint: Some(fingerprint.clone()),
        };
        let lease = UsbLease {
            schema_version: LEASE_SCHEMA_VERSION,
            product: PRODUCT_ID.to_string(),
            lease_id: "test".to_string(),
            bundle_path: observation.bundle_path.clone(),
            fingerprint,
            installation_id: Some(license.installation_id.clone()),
            key_id: license.key_id.clone(),
            license_digest: Some(license_digest_from_bytes(&bytes)),
            owner_pid: std::process::id(),
            managed_processes: vec![],
            issued_at: "test".to_string(),
        };
        let public = B64.encode(signing.verifying_key().to_bytes());
        with_test_license_public_key("watchdog-test", &public, || {
            assert!(check_watchdog_license(&lease, &observation).unwrap());
            let lock = OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            let failure = check_watchdog_license(&lease, &observation).unwrap_err();
            assert!(matches!(&failure, WatchdogFailure::Unverified(_)));
            assert!(failure.reason().contains("os error 32"));
            let grace = next_disconnect_state(None, false, 0, DISCONNECT_GRACE_MS);
            assert_eq!(failure.terminal_status(grace.expired), None);
            let expired = next_disconnect_state(
                grace.missing_since_ms,
                false,
                DISCONNECT_GRACE_MS,
                DISCONNECT_GRACE_MS,
            );
            assert_eq!(failure.terminal_status(expired.expired), Some("stopped"));
            assert_eq!(WatchdogFailure::Missing.terminal_status(grace.expired), None);
            assert_eq!(WatchdogFailure::Missing.terminal_status(expired.expired), Some("missing"));

            drop(lock);
            let reverified = check_watchdog_license(&lease, &observation);
            assert!(reverified.as_ref().is_ok_and(|signed| *signed));
            let recovered = next_disconnect_state(
                grace.missing_since_ms,
                reverified.is_ok(),
                55_000,
                DISCONNECT_GRACE_MS,
            );
            assert_eq!(recovered.missing_since_ms, None);
            assert!(!recovered.expired);

            fs::write(&path, serde_json::to_vec_pretty(&license).unwrap()).unwrap();
            let changed_snapshot = check_watchdog_license(&lease, &observation).unwrap_err();
            assert_eq!(changed_snapshot.terminal_status(false), Some("mismatch"));
            assert!(changed_snapshot.reason().contains("usb_toctou_changed"));
            fs::remove_file(&path).unwrap();
            let missing_file = check_watchdog_license(&lease, &observation).unwrap_err();
            assert_eq!(missing_file.terminal_status(false), Some("mismatch"));
            fs::remove_dir(&root).unwrap();
            let missing_path = check_watchdog_license(&lease, &observation).unwrap_err();
            assert!(matches!(missing_path, WatchdogFailure::Unverified(_)));
        });
    }

    #[test]
    fn signed_license_round_trip_and_tamper_rejection() {
        let signing = SigningKey::from_bytes(&[11u8; 32]);
        let mut license = new_unsigned_license(UsbFingerprint {
            volume_serial: 7,
            anchor_sha256: "b".repeat(64),
            bundle_relative_path: "codex".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        });
        let payload = unsigned_license_payload(&license).unwrap();
        license.signature = Some(B64.encode(signing.sign(&payload).to_bytes()));
        let public = B64.encode(signing.verifying_key().to_bytes());
        assert!(verify_signature_with_key(&license, &public).is_ok());
        license.fingerprint.volume_serial = 8;
        assert!(verify_signature_with_key(&license, &public).is_err());
    }

    #[test]
    fn legacy_v1_signed_license_without_anchor_schema_still_verifies() {
        let signing = SigningKey::from_bytes(&[12u8; 32]);
        let license = new_unsigned_license(UsbFingerprint {
            volume_serial: 7,
            anchor_sha256: "c".repeat(64),
            bundle_relative_path: "codex".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V1,
        });
        let signature = B64.encode(
            signing
                .sign(&legacy_unsigned_license_payload(&license).unwrap())
                .to_bytes(),
        );
        let mut legacy_json = serde_json::to_value(&license).unwrap();
        legacy_json["fingerprint"]
            .as_object_mut()
            .unwrap()
            .remove("anchorSchema");
        legacy_json["signature"] = serde_json::Value::String(signature);
        let legacy: UsbLicense = serde_json::from_value(legacy_json).unwrap();
        let public = B64.encode(signing.verifying_key().to_bytes());
        assert_eq!(legacy.fingerprint.anchor_schema, ANCHOR_SCHEMA_V1);
        assert!(verify_signature_with_key(&legacy, &public).is_ok());
    }

    fn anchor_fixture(manifest: &str, usb_manifest: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("codex-usb-anchor-test-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join("payload")).unwrap();
        fs::write(root.join("manifest.json"), manifest).unwrap();
        fs::write(root.join("usb-manifest.json"), usb_manifest).unwrap();
        fs::write(
            root.join("SHA256SUMS.txt"),
            format!("{}  payload/OpenAI.Codex_x64.msix\n", "a".repeat(64)),
        )
        .unwrap();
        root
    }

    #[test]
    fn v2_anchor_ignores_only_allow_listed_mutable_metadata() {
        let root = anchor_fixture(
            r#"{
                "packageName": "OpenAI.Codex",
                "codexDesktopVersion": "26.1.1",
                "packageVersion": "26.1.1.0",
                "releaseTag": "v26.1.1",
                "architecture": "x64",
                "payload": {
                    "path": "payload/OpenAI.Codex_x64.msix",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "size": 11
                },
                "immutable": {"z": 2, "a": [true, null]}
            }"#,
            r#"{
                "schemaVersion": 2,
                "product": "codex-usb-oneclick",
                "codexInstaller": {
                    "file": "CodexDesktopSetup.exe",
                    "payload": "payload/OpenAI.Codex_x64.msix",
                    "payloadSha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "payloadSize": 11
                },
                "programLayout": {"mode": "verified-msix-extraction", "codexRoot": "apps/Codex"}
            }"#,
        );
        assert_eq!(bundle_anchor_schema(&root).unwrap(), ANCHOR_SCHEMA_V2);
        let original = anchor_sha256(&root).unwrap();

        let mut manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("manifest.json")).unwrap()).unwrap();
        manifest["codexDesktopVersion"] = serde_json::Value::String("26.2.2".to_string());
        manifest["packageVersion"] = serde_json::Value::String("26.2.2.0".to_string());
        manifest["releaseTag"] = serde_json::Value::String("v26.2.2".to_string());
        manifest["payload"]["sha256"] = serde_json::Value::String("b".repeat(64));
        manifest["payload"]["size"] = serde_json::Value::Number(22.into());
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let mut usb_manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("usb-manifest.json")).unwrap())
                .unwrap();
        usb_manifest["codexInstaller"]["payloadSha256"] = serde_json::Value::String("b".repeat(64));
        usb_manifest["codexInstaller"]["payloadSize"] = serde_json::Value::Number(22.into());
        fs::write(
            root.join("usb-manifest.json"),
            serde_json::to_vec_pretty(&usb_manifest).unwrap(),
        )
        .unwrap();

        assert_eq!(anchor_sha256(&root).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn v2_anchor_changes_when_an_immutable_field_changes() {
        let root = anchor_fixture(
            r#"{
                "packageName": "OpenAI.Codex",
                "architecture": "x64",
                "payload": {"path": "payload/OpenAI.Codex_x64.msix", "sha256": "a", "size": 1}
            }"#,
            r#"{
                "schemaVersion": 2,
                "product": "codex-usb-oneclick",
                "codexInstaller": {"payload": "payload/OpenAI.Codex_x64.msix", "payloadSha256": "a", "payloadSize": 1}
            }"#,
        );
        let original = anchor_sha256(&root).unwrap();
        let mut manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("manifest.json")).unwrap()).unwrap();
        manifest["payload"]["path"] =
            serde_json::Value::String("payload/OpenAI.Codex_arm64.msix".to_string());
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("SHA256SUMS.txt"),
            format!("{}  payload/OpenAI.Codex_arm64.msix\n", "a".repeat(64)),
        )
        .unwrap();
        assert_ne!(anchor_sha256(&root).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn v1_anchor_keeps_historical_raw_bytes() {
        let root = anchor_fixture(
            r#"{"packageName":"OpenAI.Codex","codexDesktopVersion":"26.1.1"}"#,
            r#"{"schemaVersion":1,"product":"codex-usb-oneclick"}"#,
        );
        assert_eq!(bundle_anchor_schema(&root).unwrap(), ANCHOR_SCHEMA_V1);
        assert_eq!(
            anchor_sha256(&root).unwrap(),
            raw_anchor_sha256(&root).unwrap()
        );
        let original = anchor_sha256(&root).unwrap();
        fs::write(
            root.join("manifest.json"),
            r#"{ "packageName": "OpenAI.Codex", "codexDesktopVersion": "26.1.1" }"#,
        )
        .unwrap();
        assert_ne!(anchor_sha256(&root).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_fingerprint_json_defaults_anchor_schema_to_v1() {
        let fingerprint_json = serde_json::json!({
            "volumeSerial": 42,
            "anchorSha256": "a".repeat(64),
            "bundleRelativePath": "codex"
        });
        let fingerprint: UsbFingerprint = serde_json::from_value(fingerprint_json.clone()).unwrap();
        assert_eq!(fingerprint.anchor_schema, ANCHOR_SCHEMA_V1);

        let license: UsbLicense = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "product": PRODUCT_ID,
            "installationId": "00000000-0000-0000-0000-000000000002",
            "fingerprint": fingerprint_json,
            "issuedAt": "1"
        }))
        .unwrap();
        assert_eq!(license.fingerprint.anchor_schema, ANCHOR_SCHEMA_V1);
        assert_eq!(
            serde_json::to_value(&license).unwrap()["fingerprint"]["anchorSchema"],
            ANCHOR_SCHEMA_V1
        );

        let lease: UsbLease = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1,
            "product": PRODUCT_ID,
            "leaseId": "legacy-lease",
            "bundlePath": "D:\\codex",
            "fingerprint": {
                "volumeSerial": 42,
                "anchorSha256": "a".repeat(64),
                "bundleRelativePath": "codex"
            },
            "ownerPid": 7,
            "managedProcesses": [],
            "issuedAt": "now"
        }))
        .unwrap();
        assert_eq!(lease.fingerprint.anchor_schema, ANCHOR_SCHEMA_V1);
    }

    #[test]
    fn process_scope_uses_pid_and_image_marker() {
        assert_eq!(
            executable_name(r"C:\Programs\CodexSwitch.exe"),
            Some("codexswitch.exe".to_string())
        );
        assert_eq!(
            executable_name("/opt/codex/Codex.exe"),
            Some("codex.exe".to_string())
        );
        assert!(executable_name("Codex.exe").is_some());
        assert!(executable_name("C:\\Programs\\").is_none());
    }

    #[test]
    fn manifest_entry_outside_bundle_is_not_registered_or_terminated() {
        let temp = std::env::temp_dir().join(format!("codex-usb-entry-path-{}", Uuid::new_v4()));
        let bundle_codex = temp.join("bundle").join("apps").join("Codex");
        let unrelated_root = temp.join("other").join("apps").join("Codex");
        fs::create_dir_all(&bundle_codex).unwrap();
        fs::create_dir_all(&unrelated_root).unwrap();
        let authorized = bundle_codex.join("ChatGPT.exe");
        let unrelated = unrelated_root.join("ChatGPT.exe");
        fs::write(&authorized, b"fixture").unwrap();
        fs::write(&unrelated, b"fixture").unwrap();
        fs::write(
            bundle_codex.join("AppxManifest.xml"),
            r#"<Package><Applications><Application Id="App" Executable="app/ChatGPT.exe" /></Applications></Package>"#,
        )
        .unwrap();

        assert!(codex_image_is_owned_by_root(
            &bundle_codex,
            &authorized,
            &authorized
        ));
        assert!(!codex_image_is_owned_by_root(
            &bundle_codex,
            &unrelated,
            &unrelated
        ));
        assert!(!codex_image_is_owned_by_root(
            &bundle_codex,
            &authorized,
            &unrelated
        ));

        let _ = fs::remove_dir_all(temp);
    }

    #[cfg(windows)]
    #[test]
    fn revocation_closes_only_manifest_entry_and_preserves_manager_and_other_bundle() {
        use std::process::{Child, Stdio};
        use std::thread;

        let temp = std::env::temp_dir().join(format!("codex-usb-process-test-{}", Uuid::new_v4()));
        let bundle_root = temp.join("bundle");
        let bundle_codex = bundle_root.join("apps").join("Codex");
        let other_codex = temp.join("other").join("apps").join("Codex");
        fs::create_dir_all(&bundle_codex).unwrap();
        fs::create_dir_all(&other_codex).unwrap();
        let current_exe = std::env::current_exe().unwrap();
        let authorized_entry = bundle_codex.join("ChatGPT.exe");
        let unrelated_entry = other_codex.join("ChatGPT.exe");
        let manager_exe = bundle_root.join("CodexAppManager.exe");
        fs::copy(&current_exe, &authorized_entry).unwrap();
        fs::copy(&current_exe, &unrelated_entry).unwrap();
        fs::copy(&current_exe, &manager_exe).unwrap();
        for root in [&bundle_codex, &other_codex] {
            fs::write(
                root.join("AppxManifest.xml"),
                r#"<Package><Applications><Application Id="App" Executable="app/ChatGPT.exe" /></Applications></Package>"#,
            )
            .unwrap();
        }

        let target_ready = temp.join("target.ready");
        let descendant_ready = temp.join("descendant.ready");
        let mut target = spawn_guard_core_fixture(
            &authorized_entry,
            "parent",
            &target_ready,
            Some(&descendant_ready),
        );
        let target_pid = wait_for_fixture_pid(&target_ready);
        let descendant_pid = wait_for_fixture_pid(&descendant_ready);
        assert_eq!(target.id(), target_pid);

        let unrelated_ready = temp.join("unrelated.ready");
        let mut unrelated =
            spawn_guard_core_fixture(&unrelated_entry, "leaf", &unrelated_ready, None);
        let unrelated_pid = wait_for_fixture_pid(&unrelated_ready);
        assert_eq!(unrelated.id(), unrelated_pid);

        let manager_ready = temp.join("manager.ready");
        let mut manager = spawn_guard_core_fixture(&manager_exe, "leaf", &manager_ready, None);
        let manager_pid = wait_for_fixture_pid(&manager_ready);
        assert_eq!(manager.id(), manager_pid);

        let fingerprint = UsbFingerprint {
            volume_serial: 123,
            anchor_sha256: "ab".repeat(32),
            bundle_relative_path: "fixture".to_string(),
            anchor_schema: ANCHOR_SCHEMA_V3,
        };
        let lease = UsbLease {
            schema_version: LEASE_SCHEMA_VERSION,
            product: PRODUCT_ID.to_string(),
            lease_id: Uuid::new_v4().to_string(),
            bundle_path: temp.join("bundle").to_string_lossy().into_owned(),
            fingerprint,
            installation_id: Some(Uuid::new_v4().to_string()),
            key_id: Some("fixture-key".to_string()),
            license_digest: Some("cd".repeat(32)),
            owner_pid: std::process::id(),
            managed_processes: vec![
                ManagedProcess {
                    pid: target_pid,
                    role: "codex".to_string(),
                    executable: Some(
                        authorized_entry
                            .canonicalize()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    started_at_ms: 1,
                },
                ManagedProcess {
                    pid: unrelated_pid,
                    role: "codex".to_string(),
                    executable: Some(
                        unrelated_entry
                            .canonicalize()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    started_at_ms: 1,
                },
            ],
            issued_at: "test".to_string(),
        };

        let mut verified = Vec::new();
        retain_verified_usb_codex_processes(&bundle_root, &lease.managed_processes, &mut verified);
        assert_eq!(verified.len(), 1);
        let detached = UsbLease {
            bundle_path: temp.join("detached").to_string_lossy().into_owned(),
            ..lease.clone()
        };
        assert_eq!(terminate_managed_processes(&detached), 0);
        assert!(test_process_is_running(target_pid));
        assert_eq!(terminate_managed_processes_with_verified_codex(&detached, &verified), 1);
        assert!(!test_process_is_running(target_pid));
        assert!(test_process_is_running(unrelated_pid));
        assert!(test_process_is_running(descendant_pid));

        close_codex_entry_processes_for_revocation(&bundle_root).unwrap();
        assert!(!test_process_is_running(descendant_pid));
        assert!(test_process_is_running(unrelated_pid));
        assert!(test_process_is_running(manager_pid));

        stop_test_process(unrelated_pid);
        stop_test_process(manager_pid);
        let _ = target.wait();
        let _ = unrelated.wait();
        let _ = manager.wait();
        let cleanup_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match fs::remove_dir_all(&temp) {
                Ok(()) => break,
                Err(error)
                    if error.raw_os_error() == Some(32)
                        && std::time::Instant::now() < cleanup_deadline =>
                {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(error) => panic!("remove process fixture directory: {error}"),
            }
        }

        fn spawn_guard_core_fixture(
            executable: &Path,
            mode: &str,
            ready_file: &Path,
            descendant_ready: Option<&Path>,
        ) -> Child {
            let exact_test = "app::usb_guard::tests::usb_guard_core_child_fixture";
            Command::new(executable)
                .arg("--exact")
                .arg(exact_test)
                .arg("--nocapture")
                .env("CODEX_USB_GUARD_CHILD_MODE", mode)
                .env("CODEX_USB_GUARD_CHILD_READY", ready_file)
                .env(
                    "CODEX_USB_GUARD_DESCENDANT_READY",
                    descendant_ready.unwrap_or(Path::new("")),
                )
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        fn wait_for_fixture_pid(path: &Path) -> u32 {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(text) = fs::read_to_string(path) {
                    if let Ok(pid) = text.trim().parse() {
                        return pid;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "fixture did not become ready: {path:?}"
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn usb_guard_core_child_fixture() {
        use std::process::Stdio;
        use std::thread;

        let Ok(mode) = std::env::var("CODEX_USB_GUARD_CHILD_MODE") else {
            return;
        };
        let ready_file = PathBuf::from(std::env::var_os("CODEX_USB_GUARD_CHILD_READY").unwrap());
        fs::write(&ready_file, std::process::id().to_string()).unwrap();
        if mode == "parent" {
            let descendant_ready =
                PathBuf::from(std::env::var_os("CODEX_USB_GUARD_DESCENDANT_READY").unwrap());
            let child = Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("app::usb_guard::tests::usb_guard_core_child_fixture")
                .arg("--nocapture")
                .env("CODEX_USB_GUARD_CHILD_MODE", "leaf")
                .env("CODEX_USB_GUARD_CHILD_READY", &descendant_ready)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            drop(child);
        }
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }

    #[cfg(windows)]
    fn test_process_is_running(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            return false;
        }
        let running = unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
        unsafe { windows_sys::Win32::Foundation::CloseHandle(process) };
        running
    }

    #[cfg(windows)]
    fn stop_test_process(pid: u32) {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, WaitForSingleObject,
        };
        let process = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            return;
        }
        if unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT {
            let _ = unsafe { TerminateProcess(process, 1) };
            let _ = unsafe { WaitForSingleObject(process, 5_000) };
        }
        unsafe { windows_sys::Win32::Foundation::CloseHandle(process) };
    }

    #[test]
    fn local_guard_refresh_compares_content_not_presence() {
        let root =
            std::env::temp_dir().join(format!("codex-usb-guard-refresh-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("source.exe");
        let target = root.join("target.exe");
        fs::write(&source, b"new-manager-binary").unwrap();
        let digest = file_sha256(&source).unwrap();
        assert!(!guard_binary_is_current(&digest, &target).unwrap());
        fs::write(&target, b"old-manager-binary").unwrap();
        assert!(!guard_binary_is_current(&digest, &target).unwrap());
        fs::write(&target, b"new-manager-binary").unwrap();
        assert!(guard_binary_is_current(&digest, &target).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
