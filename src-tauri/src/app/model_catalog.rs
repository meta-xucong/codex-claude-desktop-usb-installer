//! Gateway discovery and capability diagnostics, separate from Codex's catalog.
//! No discovered model is advertised as a native Code Agent without evidence.
use crate::app::model_capability::{
    select_ready_default, AutoSetupCandidate, AutoSetupCandidateStatus, AutoSetupCheckpoint,
    AutoSetupPhase, CapabilityContext, CapabilitySidecar, ModelCapabilityReport, ModelState,
    EVIDENCE_TTL_SECONDS, SIDECAR_IDENTITY,
};
use crate::app::model_diagnostics::{digest_hex, safe_identifier, ProbeError};
#[cfg(windows)]
use crate::app::model_native_probe;
use crate::app::model_probe::{ProbeClient, BODY_LIMIT, REFRESH_BUDGET};
use crate::app::{atomic_file, model_selection_client, paths, usb_guard};
use crate::errors::AppError;
use serde::{Deserialize, Serialize};
#[path = "model_catalog_activation.rs"]
mod activation;
pub use activation::{NativeRuntimeTarget, NativeVerificationOptions};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering as AtomicOrdering},
    Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs};

// The 50957 catalog with Astra leaves less than 30 KiB at 1 MiB.
// Only local model catalogs need more room. HTTP and settings limits stay unchanged.
pub(crate) const CATALOG_LIMIT: usize = 2 * 1024 * 1024;
const ASTRA: &str = "gpt-6.3-astra";
const CATALOG_FILE_NAME: &str = "codex-usb-native-model-catalog.json";
const SIDECAR_FILE_NAME: &str = "codex-usb-model-capabilities.json";
const CONFIG_FILE_NAME: &str = "config.toml";
const RELOAD_MARKER_FILE_NAME: &str = "codex-usb-native-model-catalog.reload";
const RESET_PENDING_FILE_NAME: &str = "codex-usb-native-model-catalog.reset-pending";
const RESET_PENDING_CONTENTS: &[u8] = b"404token-unified-api-internal:model-catalog-reset:v1\n";
const CATALOG_IDENTITY: &str = "404token-unified-api-internal";
pub(crate) const CATALOG_CLIENT_VERSION: &str = "codex-usb-gateway-2";
const LEGACY_MODEL_BASE_INSTRUCTIONS: &str = "You are Codex, a coding agent. Help the user with software engineering tasks by inspecting the workspace, making focused changes, and verifying your work.";
const LEGACY_FALLBACK_MODEL_BASE_INSTRUCTIONS: &str = "You are Codex, a coding agent. Help users with software engineering tasks by inspecting the workspace, making focused changes, and verifying your work.";
const LEGACY_MODEL_DESCRIPTION: &str =
    "Text model supplied by the configured gateway; only one text response was verified.";
const MODEL_DESCRIPTION: &str = "Gateway model supplied by the configured provider; text response verified, image understanding not separately tested.";
pub(crate) const MODEL_BASE_INSTRUCTIONS: &str = "You are Codex, a coding agent. Help with software engineering by inspecting the workspace, making focused changes, and verifying your work. Use only tools and capabilities available in this session. Claim image observations or successful actions only when supported by tool output. If image input or a tool is explicitly unsupported, report the limitation, do not invent results or repeat the same failing call, and continue only with supported work or ask for usable input. For external-provider delegation, if a handoff is opaque or unconfirmed, do not decode or loop-retry it, and continue locally. On Windows, use the active shell syntax, configured USB Python runtime, and UTF-8 for text/JSON. State completion only from visible evidence.";
const CONFIG_BEGIN: &str = "# BEGIN CODEX-USB-NATIVE-MODEL-CATALOG v1";
const CONFIG_END: &str = "# END CODEX-USB-NATIVE-MODEL-CATALOG v1";
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CATALOG_MUTATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub(crate) static FILE_LOCK: Mutex<()> = Mutex::new(());
static PREPARED_NATIVE_CATALOG: Mutex<Option<(NativeCatalogSource, Value)>> = Mutex::new(None);
static RELOAD_MARKER_LOCK: Mutex<()> = Mutex::new(());
const RUN_HISTORY_LIMIT: usize = 256;
static RUNS: Mutex<RunRegistry> = Mutex::new(RunRegistry {
    active: None,
    cancelled_before_start: BTreeSet::new(),
    finished: VecDeque::new(),
});

pub(crate) fn verified_codex_runtime_for_catalog(
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<activation::VerifiedRuntime, activation::VerifiedRuntimeFailure> {
    activation::verified_catalog_runtime(cancelled, deadline)
}

async fn with_catalog_mutation_lock<T>(
    lock: &tokio::sync::Mutex<()>,
    operation: impl Future<Output = T>,
) -> T {
    let _guard = lock.lock().await;
    operation.await
}

struct RegisteredRun {
    id: String,
    cancelled: Arc<AtomicBool>,
}
struct RunRegistry {
    active: Option<RegisteredRun>,
    cancelled_before_start: BTreeSet<String>,
    finished: VecDeque<String>,
}
#[derive(Debug, PartialEq, Eq)]
enum RunAdmission {
    Busy,
    Cancelled,
    Finished,
}
impl RunRegistry {
    fn remember_finished(&mut self, id: &str) {
        if !self.finished.iter().any(|entry| entry == id) {
            self.finished.push_back(id.into());
            if self.finished.len() > RUN_HISTORY_LIMIT {
                self.finished.pop_front();
            }
        }
    }
    fn begin(&mut self, id: &str) -> Result<Arc<AtomicBool>, RunAdmission> {
        if self.finished.iter().any(|entry| entry == id) {
            return Err(RunAdmission::Finished);
        }
        if self.cancelled_before_start.remove(id) {
            self.remember_finished(id);
            return Err(RunAdmission::Cancelled);
        }
        // Never evict an acknowledged cancellation just to admit more work.
        if self.active.is_some() || self.cancelled_before_start.len() >= RUN_HISTORY_LIMIT {
            return Err(RunAdmission::Busy);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active = Some(RegisteredRun {
            id: id.into(),
            cancelled: cancelled.clone(),
        });
        Ok(cancelled)
    }
    fn cancel(&mut self, id: &str) -> bool {
        if let Some(active) = self.active.as_ref().filter(|run| run.id == id) {
            active.cancelled.store(true, AtomicOrdering::Release);
            return true;
        }
        if self.finished.iter().any(|entry| entry == id) {
            return false;
        }
        if self.cancelled_before_start.contains(id) {
            return true;
        }
        if self.cancelled_before_start.len() >= RUN_HISTORY_LIMIT {
            return false;
        }
        self.cancelled_before_start.insert(id.into());
        true
    }
    fn finish(&mut self, id: &str) {
        if self.active.as_ref().is_some_and(|run| run.id == id) {
            self.active = None;
            self.remember_finished(id);
        }
    }
}
fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

const AUTO_SETUP_CLOCK_SOURCE: &str = "windows:GetTickCount64-ms";
const AUTO_SETUP_BOOT_SOURCE: &str = "Win32_OperatingSystem.LastBootUpTime";
const AUTO_SETUP_CHECKPOINT_RESULT_CODES: &[&str] = &[
    "probe-inflight",
    "gateway-complete",
    "gateway-incomplete",
    "native-complete",
    "native-incomplete",
    "previous-process-result-untrusted",
    "deadline-exhausted",
    "cancelled",
    "apply-complete",
    "apply-incomplete",
    "operation-incomplete",
];

#[derive(Debug, Clone)]
struct SetupClock {
    boot_identity: String,
    monotonic_ms: u64,
    utc_now: String,
    unix_now: u64,
}

fn format_unix_utc(seconds: u64) -> Option<String> {
    let seconds = i64::try_from(seconds).ok()?;
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let z = days.checked_add(719_468)?;
    let era = if z >= 0 { z } else { z - 146_096 }.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    let hour = day_seconds / 3_600;
    let minute = day_seconds % 3_600 / 60;
    let second = day_seconds % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

#[cfg(windows)]
fn read_setup_clock() -> Option<SetupClock> {
    use std::os::windows::process::CommandExt;
    let system_root = env::var_os("SystemRoot")?;
    let powershell = PathBuf::from(system_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let mut child = std::process::Command::new(powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference='Stop'; $v=(Get-CimInstance -ClassName Win32_OperatingSystem -ErrorAction Stop).LastBootUpTime; [Console]::Write($v.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ss.fffffffZ',[Globalization.CultureInfo]::InvariantCulture))",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .ok()?;
    let process_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        if Instant::now() >= process_deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let boot_identity = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    if !valid_rfc3339_utc(&boot_identity) {
        return None;
    }
    let monotonic_ms = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    let unix_now = unix_seconds();
    Some(SetupClock {
        boot_identity,
        monotonic_ms,
        utc_now: format_unix_utc(unix_now)?,
        unix_now,
    })
}

#[cfg(not(windows))]
fn read_setup_clock() -> Option<SetupClock> {
    None
}

#[cfg(windows)]
fn windows_tick_now() -> Option<u64> {
    Some(unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() })
}

#[cfg(not(windows))]
fn windows_tick_now() -> Option<u64> {
    None
}

fn valid_auto_setup_checkpoint_shape(checkpoint: &AutoSetupCheckpoint) -> bool {
    let mut seen = BTreeSet::new();
    valid_run_id(&checkpoint.operation_id)
        && valid_git_revision(&checkpoint.service_revision)
        && checkpoint.authorization_scope_sha256.len() == 64
        && checkpoint
            .authorization_scope_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        && valid_rfc3339_utc(&checkpoint.started_at_utc)
        && valid_rfc3339_utc(&checkpoint.deadline_utc)
        && checkpoint.started_at_utc < checkpoint.deadline_utc
        && checkpoint.monotonic_clock_source == AUTO_SETUP_CLOCK_SOURCE
        && checkpoint.boot_identity_source == AUTO_SETUP_BOOT_SOURCE
        && valid_rfc3339_utc(&checkpoint.boot_identity)
        && checkpoint
            .deadline_monotonic_ms
            .checked_sub(checkpoint.started_monotonic_ms)
            == Some(activation::AUTO_SETUP_BUDGET.as_millis() as u64)
        && (1..=3).contains(&checkpoint.candidates.len())
        && checkpoint.candidates.iter().all(|candidate| {
            safe_identifier(&candidate.model_id)
                && seen.insert(candidate.model_id.as_str())
                && candidate
                    .result_code
                    .as_deref()
                    .is_none_or(|code| AUTO_SETUP_CHECKPOINT_RESULT_CODES.contains(&code))
        })
}

fn read_auto_setup_checkpoint(
    bytes: Option<&[u8]>,
) -> Result<Option<AutoSetupCheckpoint>, AppError> {
    let Some(bytes) = bytes else { return Ok(None) };
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| engine("能力 sidecar 损坏，保留原文件"))?;
    if value.get("identity").and_then(Value::as_str) != Some(SIDECAR_IDENTITY) {
        return Err(engine("能力 sidecar 非本管理器所有，未覆盖"));
    }
    let version = value
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    if !matches!(version, 1..=3) {
        return Err(engine("能力 sidecar schema 不支持，未覆盖"));
    }
    let Some(checkpoint) = value.get("autoSetup").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if version != 3 {
        return Err(engine("能力 sidecar 自动配置检查点版本不匹配，未覆盖"));
    }
    let checkpoint: AutoSetupCheckpoint = serde_json::from_value(checkpoint.clone())
        .map_err(|_| engine("能力 sidecar 自动配置检查点损坏，未覆盖"))?;
    if !valid_auto_setup_checkpoint_shape(&checkpoint) {
        return Err(engine("能力 sidecar 自动配置检查点无效，未覆盖"));
    }
    Ok(Some(checkpoint))
}

fn new_auto_setup_checkpoint(
    operation_id: &str,
    candidates: &[String],
    service_revision: &str,
    authorization_scope_sha256: &str,
    clock: &SetupClock,
) -> Result<AutoSetupCheckpoint, AppError> {
    let budget_ms = activation::AUTO_SETUP_BUDGET.as_millis() as u64;
    let deadline_monotonic_ms = clock
        .monotonic_ms
        .checked_add(budget_ms)
        .ok_or_else(|| engine("单调时钟检查点溢出；未发送模型请求"))?;
    let deadline_unix = clock
        .unix_now
        .checked_add(activation::AUTO_SETUP_BUDGET.as_secs())
        .ok_or_else(|| engine("检查点时间溢出；未发送模型请求"))?;
    let checkpoint = AutoSetupCheckpoint {
        operation_id: operation_id.to_owned(),
        phase: AutoSetupPhase::GatewayVerification,
        service_revision: service_revision.to_owned(),
        authorization_scope_sha256: authorization_scope_sha256.to_owned(),
        started_at_utc: clock.utc_now.clone(),
        deadline_utc: format_unix_utc(deadline_unix)
            .ok_or_else(|| engine("无法格式化检查点时间；未发送模型请求"))?,
        monotonic_clock_source: AUTO_SETUP_CLOCK_SOURCE.into(),
        boot_identity_source: AUTO_SETUP_BOOT_SOURCE.into(),
        boot_identity: clock.boot_identity.clone(),
        started_monotonic_ms: clock.monotonic_ms,
        deadline_monotonic_ms,
        candidates: candidates
            .iter()
            .map(|model_id| AutoSetupCandidate {
                model_id: model_id.clone(),
                status: AutoSetupCandidateStatus::Untouched,
                result_code: None,
            })
            .collect(),
    };
    if !valid_auto_setup_checkpoint_shape(&checkpoint) {
        return Err(engine("自动配置检查点结构无效；未发送模型请求"));
    }
    Ok(checkpoint)
}

fn auto_setup_checkpoint_matches_resume(
    checkpoint: &AutoSetupCheckpoint,
    now: &SetupClock,
    service_revision: &str,
    authorization_scope_sha256: &str,
    candidate_ids: &[String],
) -> bool {
    valid_auto_setup_checkpoint_shape(checkpoint)
        && checkpoint.boot_identity == now.boot_identity
        && checkpoint.phase != AutoSetupPhase::ApplyPending
        && checkpoint.phase != AutoSetupPhase::Complete
        && now.monotonic_ms < checkpoint.deadline_monotonic_ms
        && checkpoint.service_revision == service_revision
        && checkpoint.authorization_scope_sha256 == authorization_scope_sha256
        && checkpoint
            .candidates
            .iter()
            .map(|candidate| candidate.model_id.clone())
            .collect::<Vec<_>>()
            == candidate_ids
}

fn mark_prior_candidate_results_untrusted(checkpoint: &mut AutoSetupCheckpoint) {
    for candidate in &mut checkpoint.candidates {
        if candidate.status != AutoSetupCandidateStatus::Untouched {
            candidate.status = AutoSetupCandidateStatus::Uncertain;
            candidate.result_code = Some("previous-process-result-untrusted".into());
        }
    }
}

fn has_untouched_auto_candidates(checkpoint: &AutoSetupCheckpoint) -> bool {
    checkpoint
        .candidates
        .iter()
        .any(|candidate| candidate.status == AutoSetupCandidateStatus::Untouched)
}

fn persist_auto_setup_checkpoint(
    path: &Path,
    expected_bytes: &mut Option<Vec<u8>>,
    context: &CapabilityContext,
    models: &[ModelCapabilityReport],
    checkpoint: &AutoSetupCheckpoint,
    binding: &codex_usb_license::UsbAccountBinding,
    home: &Path,
) -> Result<(), AppError> {
    if !valid_auto_setup_checkpoint_shape(checkpoint) {
        return Err(engine("自动配置检查点无效；未发送后续模型请求"));
    }
    let _files = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if usb_guard::authorized_account_binding()?.as_ref() != Some(binding)
        || codex_home_dir().as_deref() != Some(home)
    {
        return Err(engine("U 盘绑定或 Codex 用户目录已变化；未继续模型请求"));
    }
    if read_optional(path)? != *expected_bytes {
        return Err(engine(
            "能力 sidecar 已被其他进程修改；未覆盖，未继续模型请求",
        ));
    }
    let backup = atomic_file::backup_path(path);
    regular_or_absent(&backup)?;
    if backup.exists() && !owned_json(&backup, SIDECAR_IDENTITY) {
        return Err(engine("能力备份不归本管理器所有，未覆盖"));
    }
    let sidecar = CapabilitySidecar {
        schema_version: 3,
        identity: SIDECAR_IDENTITY.into(),
        context: context.clone(),
        fetched_at: unix_seconds(),
        models: models.to_vec(),
        auto_setup: Some(checkpoint.clone()),
    };
    let bytes = serde_json::to_vec_pretty(&sidecar).map_err(|_| engine("能力检查点序列化失败"))?;
    if bytes.len() > BODY_LIMIT {
        return Err(engine("能力检查点超过本地大小限制"));
    }
    atomic_file::write_atomic(path, &bytes)
        .map_err(|_| engine("能力检查点原子写入失败，未发送后续模型请求"))?;
    *expected_bytes = Some(bytes);
    Ok(())
}

fn commit_completed_auto_setup_checkpoint<R, W, C>(
    expected_sidecar_bytes: &Option<Vec<u8>>,
    bytes: &[u8],
    read_current: R,
    write_atomic: W,
    confirm_setup_complete: C,
) -> Result<(), AppError>
where
    R: FnMut() -> Result<Option<Vec<u8>>, AppError>,
    W: FnOnce(&[u8]) -> Result<(), AppError>,
    C: FnOnce() -> Result<(), &'static str>,
{
    let mut read_current = read_current;
    if bytes.len() > BODY_LIMIT {
        return Err(engine("最终检查点超过本地大小限制"));
    }
    if read_current()? != *expected_sidecar_bytes {
        return Err(engine("配置应用后能力文件被其他进程修改；结果未确认为完成"));
    }
    write_atomic(bytes).map_err(|_| engine("最终检查点写入失败；配置完成状态未确认"))?;
    if read_current()?.as_deref() != Some(bytes) {
        return Err(engine("最终检查点回读失败；配置完成状态未确认"));
    }
    confirm_setup_complete()
        .map_err(|_| engine("最终检查点已写入，但当前模型配置 proof 未能最终确认"))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn complete_auto_setup_after_apply<R, W, C>(
    applied: bool,
    checkpoint: Option<&mut AutoSetupCheckpoint>,
    default_model: Option<&str>,
    context: &CapabilityContext,
    fetched_at: u64,
    models: &[ModelCapabilityReport],
    expected_sidecar_bytes: &mut Option<Vec<u8>>,
    read_current: R,
    write_atomic: W,
    confirm_setup_complete: C,
) -> Result<(), AppError>
where
    R: FnMut() -> Result<Option<Vec<u8>>, AppError>,
    W: FnOnce(&[u8]) -> Result<(), AppError>,
    C: FnOnce() -> Result<(), &'static str>,
{
    if !applied {
        return Ok(());
    }
    let checkpoint = checkpoint.ok_or_else(|| engine("模型已应用但缺少自动配置完成检查点"))?;
    if checkpoint.phase != AutoSetupPhase::ApplyPending {
        return Err(engine("自动配置阶段不是待应用状态；未确认完成"));
    }
    let default_model =
        default_model.ok_or_else(|| engine("已应用模型缺少默认模型 ID；未确认完成"))?;
    let candidate = checkpoint
        .candidates
        .iter_mut()
        .find(|candidate| candidate.model_id == default_model)
        .ok_or_else(|| engine("默认模型不在认证候选检查点中；未确认完成"))?;
    if candidate.status != AutoSetupCandidateStatus::NativeComplete {
        return Err(engine("默认模型没有当前进程原生验证结果；未确认完成"));
    }
    candidate.result_code = Some("apply-complete".into());
    checkpoint.phase = AutoSetupPhase::Complete;
    if !valid_auto_setup_checkpoint_shape(checkpoint) {
        return Err(engine("自动配置完成检查点无效；未确认完成"));
    }
    let completed = CapabilitySidecar {
        schema_version: 3,
        identity: SIDECAR_IDENTITY.into(),
        context: context.clone(),
        fetched_at,
        models: models.to_vec(),
        auto_setup: Some(checkpoint.clone()),
    };
    let completed_bytes =
        serde_json::to_vec_pretty(&completed).map_err(|_| engine("最终检查点序列化失败"))?;
    commit_completed_auto_setup_checkpoint(
        expected_sidecar_bytes,
        &completed_bytes,
        read_current,
        write_atomic,
        confirm_setup_complete,
    )?;
    *expected_sidecar_bytes = Some(completed_bytes);
    Ok(())
}

fn should_probe_gateway_model(
    native_requested: bool,
    certified_model_ids: &[String],
    model_id: &str,
) -> bool {
    native_requested
        && certified_model_ids
            .iter()
            .any(|candidate| candidate == model_id)
}

fn gateway_matrix_complete(model: &ModelCapabilityReport) -> bool {
    use crate::app::model_capability::CapabilityState;
    model.evidence_scope == crate::app::model_capability::EvidenceScope::Gateway
        && model.error_code.is_none()
        && [
            model.checks.text,
            model.checks.single_tool,
            model.checks.tool_result,
            model.checks.multiple_tools,
            model.checks.tool_error,
            model.checks.stream,
            model.checks.multi_turn,
        ]
        .iter()
        .all(|state| *state == CapabilityState::Verified)
}

const CODEX_COMPATIBILITY_PROFILE: &str = "codex-responses-tool-use-v1";
const CODEX_CERTIFICATION_PREFIX: &str = "t0-final-c4d48cf75-404token-";
const CODEX_EVIDENCE_TIME_SOURCE: &str = "delivery_artifact_last_write_utc";
const CODEX_CERTIFICATION_EVIDENCE_SHA256: &str =
    "5EBAA126CB23033766027B81B14CA0FC10D11221BE90C379B79AA15998EFB7F5";
const REQUIRED_CODEX_CAPABILITIES: [&str; 8] = [
    "responses",
    "streaming",
    "tool_calls",
    "tool_results",
    "continuation",
    "parallel_tools",
    "error_recovery",
    "compact",
];

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CompatibilityModel {
    id: String,
    certification_id: String,
    capabilities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CompatibilityManifest {
    schema_version: u32,
    service_revision: String,
    profile_id: String,
    evidence_recorded_at: String,
    evidence_time_source: String,
    model_priority: Vec<String>,
    default_model_id: String,
    models: Vec<CompatibilityModel>,
}

fn validate_compatibility_manifest(
    manifest_payload: &Value,
    models_payload: &Value,
    api_key: &str,
) -> Result<CompatibilityManifest, &'static str> {
    let mut manifest: CompatibilityManifest = serde_json::from_value(manifest_payload.clone())
        .map_err(|_| "compatibility-manifest-invalid")?;
    if manifest.schema_version != 1
        || manifest.profile_id != CODEX_COMPATIBILITY_PROFILE
        || !valid_git_revision(&manifest.service_revision)
        || !valid_rfc3339_utc(&manifest.evidence_recorded_at)
        || manifest.evidence_time_source != CODEX_EVIDENCE_TIME_SOURCE
        || manifest.model_priority.is_empty()
        || manifest.model_priority.len() > 3
        || manifest.models.len() != manifest.model_priority.len()
        || manifest.default_model_id != manifest.model_priority[0]
    {
        return Err("compatibility-manifest-invalid");
    }
    let mut seen_ids = BTreeSet::new();
    let mut seen_certifications = BTreeSet::new();
    for (index, model) in manifest.models.iter().enumerate() {
        let id = model.id.trim();
        if !safe_identifier(id)
            || id != model.id
            || manifest.model_priority.get(index).map(String::as_str) != Some(id)
            || !seen_ids.insert(id.to_owned())
            || !seen_certifications.insert(model.certification_id.clone())
            || !valid_certification_id(&model.certification_id, id)
            || !valid_required_capabilities(&model.capabilities)
        {
            return Err("compatibility-manifest-invalid");
        }
    }

    let rows = models_payload
        .get("data")
        .or_else(|| models_payload.get("models"))
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty() && rows.len() <= 512)
        .ok_or("models-catalog-invalid")?;
    let mut visible_counts = BTreeMap::<String, usize>::new();
    for row in rows {
        let Some(id) = row
            .get("id")
            .or_else(|| row.get("slug"))
            .and_then(Value::as_str)
            .map(str::trim)
        else {
            continue;
        };
        if !safe_identifier(id) || (!api_key.is_empty() && id.contains(api_key)) {
            continue;
        }
        *visible_counts.entry(id.to_owned()).or_default() += 1;
    }
    if visible_counts.get(&manifest.default_model_id).copied() != Some(1) {
        return Err("certified-models-catalog-mismatch");
    }
    manifest
        .models
        .retain(|model| visible_counts.get(&model.id).copied() == Some(1));
    manifest.model_priority = manifest
        .models
        .iter()
        .map(|model| model.id.clone())
        .collect();
    if manifest.models.is_empty()
        || manifest.model_priority.first() != Some(&manifest.default_model_id)
    {
        return Err("no-certified-models");
    }
    Ok(manifest)
}

fn valid_git_revision(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_certification_id(value: &str, model_id: &str) -> bool {
    let prefix = format!("{CODEX_CERTIFICATION_PREFIX}{model_id}-sha256-");
    value
        .strip_prefix(&prefix)
        .is_some_and(|hash| hash.eq_ignore_ascii_case(CODEX_CERTIFICATION_EVIDENCE_SHA256))
}

fn valid_required_capabilities(capabilities: &[String]) -> bool {
    let set = capabilities
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    set.len() == capabilities.len()
        && REQUIRED_CODEX_CAPABILITIES
            .iter()
            .all(|required| set.contains(required))
        && capabilities.len() == REQUIRED_CODEX_CAPABILITIES.len()
}

fn valid_rfc3339_utc(value: &str) -> bool {
    let Some(value) = value.strip_suffix('Z') else {
        return false;
    };
    let (whole, fraction) = value
        .split_once('.')
        .map_or((value, None), |(w, f)| (w, Some(f)));
    if !whole.is_ascii()
        || whole.len() != 19
        || whole.as_bytes()[4] != b'-'
        || whole.as_bytes()[7] != b'-'
        || whole.as_bytes()[10] != b'T'
        || whole.as_bytes()[13] != b':'
        || whole.as_bytes()[16] != b':'
        || [0..4, 5..7, 8..10, 11..13, 14..16, 17..19]
            .iter()
            .any(|range| {
                !whole[range.clone()]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
            })
        || fraction.is_some_and(|fraction| {
            fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return false;
    }
    let year = whole[0..4].parse::<u32>().ok();
    let month = whole[5..7].parse::<u32>().ok();
    let day = whole[8..10].parse::<u32>().ok();
    let hour = whole[11..13].parse::<u32>().ok();
    let minute = whole[14..16].parse::<u32>().ok();
    let second = whole[17..19].parse::<u32>().ok();
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) =
        (year, month, day, hour, minute, second)
    else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    year > 0 && (1..=days_in_month).contains(&day) && hour < 24 && minute < 60 && second < 60
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeModelCatalogReport {
    pub status: String,
    pub model_count: usize,
    pub catalog_path: Option<String>,
    pub fetched_at: Option<String>,
    pub message: String,
    pub attempts: u32,
    pub error_kind: Option<String>,
    pub run_id: String,
    pub gateway_status: String,
    pub ready_count: usize,
    pub quarantined_count: usize,
    pub default_model: Option<String>,
    pub sidecar_path: Option<String>,
    pub native_status: String,
    pub activation_status: String,
    pub service_revision: Option<String>,
    pub models: Vec<ModelCapabilityReport>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeModelCatalogActionRequest {
    pub operation: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub connectivity_proof_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeModelCatalogActionReport {
    pub status: String,
    pub model_ids: Vec<String>,
    pub default_model: Option<String>,
    pub restart_required: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub commit_state: String,
    pub proof_state: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_fingerprint: Option<String>,
}
fn report(run_id: &str, status: &str, message: &str) -> NativeModelCatalogReport {
    NativeModelCatalogReport {
        status: status.into(),
        model_count: 0,
        catalog_path: None,
        fetched_at: None,
        message: message.into(),
        attempts: 0,
        error_kind: None,
        run_id: run_id.into(),
        gateway_status: "unknown".into(),
        ready_count: 0,
        quarantined_count: 0,
        default_model: None,
        sidecar_path: None,
        native_status: "not_requested".into(),
        activation_status: "not_requested".into(),
        service_revision: None,
        models: Vec::new(),
    }
}
fn engine(message: impl Into<String>) -> AppError {
    AppError::Engine(message.into())
}
fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct GatewayModel {
    raw_id: String,
    owned_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedModel {
    raw_id: String,
    canonical_id: String,
    owned_by: Option<String>,
    alias_kind: AliasKind,
    date_key: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliasKind {
    Exact,
    Stable,
    Latest,
    Date,
}

impl AliasKind {
    fn rank(self) -> u8 {
        match self {
            Self::Exact => 0,
            Self::Stable => 1,
            Self::Latest => 2,
            Self::Date => 3,
        }
    }
}

fn codex_home_dir() -> Option<PathBuf> {
    // The portable launcher passes the exact same profile path to Codex via
    // `CODEX_HOME`.  Resolve the USB profile first so a machine with a stale
    // process-level CODEX_HOME (or a different `directories` home resolver)
    // cannot receive a false "refreshed" result written to a directory that
    // the launched Codex never reads.
    if usb_guard::guard_required() {
        return usb_guard::local_data_paths()
            .ok()
            .map(|paths| paths.codex_home);
    }
    if let Some(value) = env::var_os("CODEX_HOME").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        return path.is_absolute().then_some(path);
    }
    paths::codex_home_dir()
}

fn config_path() -> Result<PathBuf, AppError> {
    codex_home_dir()
        .map(|home| config_path_for(&home))
        .ok_or_else(|| engine("无法确定 Codex 配置目录，模型目录未刷新"))
}

fn config_path_for(home: &Path) -> PathBuf {
    home.join(CONFIG_FILE_NAME)
}

fn catalog_path_for(home: &Path) -> PathBuf {
    home.join(CATALOG_FILE_NAME)
}

fn reload_marker_path() -> Result<PathBuf, AppError> {
    codex_home_dir()
        .map(|home| home.join(RELOAD_MARKER_FILE_NAME))
        .ok_or_else(|| engine("无法确定 Codex 用户目录，模型目录重载标记未写入"))
}

fn restart_marker_at(path: &Path) -> Result<Option<Vec<u8>>, AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            if metadata.len() > 256 {
                return Err(engine("模型目录重载标记格式无效，已阻止启动"));
            }
            fs::read(path)
                .map(Some)
                .map_err(|_| engine("无法读取模型目录重载标记，已阻止启动"))
        }
        Ok(_) => Err(engine("模型目录重载标记不是普通文件，已阻止启动")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(engine("无法读取模型目录重载标记，已阻止启动")),
    }
}

fn parse_gateway_models(payload: &Value) -> Vec<GatewayModel> {
    let Some(items) = payload
        .get("data")
        .or_else(|| payload.get("models"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    items
        .iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            let id = object
                .get("id")
                .or_else(|| object.get("slug"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| safe_identifier(id))?
                .to_string();
            let owned_by = object
                .get("owned_by")
                .or_else(|| object.get("ownedBy"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|owner| safe_identifier(owner))
                .map(ToOwned::to_owned);
            Some(GatewayModel {
                raw_id: id,
                owned_by,
            })
        })
        .collect()
}

fn parse_date_suffix(value: &str) -> Option<u32> {
    let digits_owned;
    let digits = if value.len() == 8 {
        value
    } else if value.len() == 10
        && value.as_bytes().get(4) == Some(&b'-')
        && value.as_bytes().get(7) == Some(&b'-')
    {
        digits_owned = value.replace('-', "");
        digits_owned.as_str()
    } else {
        return None;
    };
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let year = digits[0..4].parse::<u32>().ok()?;
    let month = digits[4..6].parse::<u32>().ok()?;
    let day = digits[6..8].parse::<u32>().ok()?;
    if !(1900..=9999).contains(&year) || !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (day <= max_day).then_some(year * 10_000 + month * 100 + day)
}

fn split_alias(raw_id: &str) -> (String, AliasKind, u32) {
    for (suffix, kind) in [
        ("-stable", AliasKind::Stable),
        ("-latest", AliasKind::Latest),
    ] {
        if raw_id.len() > suffix.len() && raw_id.to_ascii_lowercase().ends_with(suffix) {
            return (raw_id[..raw_id.len() - suffix.len()].to_string(), kind, 0);
        }
    }
    if raw_id.len() > 11 {
        let date_start = raw_id.len() - 10;
        if raw_id.as_bytes().get(date_start - 1) == Some(&b'-') {
            let suffix = &raw_id[date_start..];
            if let Some(date_key) = parse_date_suffix(suffix) {
                return (
                    raw_id[..date_start - 1].to_string(),
                    AliasKind::Date,
                    date_key,
                );
            }
        }
    }
    if let Some((base, suffix)) = raw_id.rsplit_once('-') {
        if let Some(date_key) = parse_date_suffix(suffix) {
            return (base.to_string(), AliasKind::Date, date_key);
        }
    }
    (raw_id.to_string(), AliasKind::Exact, 0)
}

fn compare_model_choice(left: &NormalizedModel, right: &NormalizedModel) -> Ordering {
    left.alias_kind
        .rank()
        .cmp(&right.alias_kind.rank())
        .then_with(|| {
            if left.alias_kind == AliasKind::Date && right.alias_kind == AliasKind::Date {
                right.date_key.cmp(&left.date_key)
            } else {
                Ordering::Equal
            }
        })
        .then_with(|| {
            left.raw_id
                .to_ascii_lowercase()
                .cmp(&right.raw_id.to_ascii_lowercase())
        })
}

fn normalize_models(models: Vec<GatewayModel>) -> Vec<NormalizedModel> {
    let mut groups: BTreeMap<String, Vec<NormalizedModel>> = BTreeMap::new();
    for model in models {
        let (canonical_id, alias_kind, date_key) = split_alias(&model.raw_id);
        let owner_key = model
            .owned_by
            .as_deref()
            .unwrap_or("other")
            .trim()
            .to_ascii_lowercase();
        let key = format!("{owner_key}\u{1f}{}", canonical_id.to_ascii_lowercase());
        groups.entry(key).or_default().push(NormalizedModel {
            raw_id: model.raw_id,
            canonical_id,
            owned_by: model.owned_by,
            alias_kind,
            date_key,
        });
    }

    groups
        .into_values()
        .filter_map(|mut group| {
            group.sort_by(compare_model_choice);
            group.into_iter().next()
        })
        .collect()
}

fn conservative_tested_model_entry(model_id: &str, owner: Option<&str>, priority: usize) -> Value {
    let display_name = owner
        .map(|owner| format!("{owner} / {model_id}"))
        .unwrap_or_else(|| model_id.to_owned());
    json!({
        "slug": model_id,
        "display_name": display_name,
        "description": MODEL_DESCRIPTION,
        "shell_type": "unified_exec",
        "visibility": "list",
        "supported_in_api": true,
        "priority": priority,
        "support_verbosity": false,
        "additional_speed_tiers": [],
        "service_tiers": [],
        "availability_nux": null,
        "upgrade": null,
        // These switches control whether Codex tells the model how to use
        // capabilities supplied by the host. Do not suppress those
        // instructions just because the gateway model has only been text-tested.
        "include_skills_usage_instructions": true,
        "include_plugin_usage_instructions": true,
        "include_apps_usage_instructions": true,
        "default_verbosity": null,
        "apply_patch_tool_type": null,
        "truncation_policy": {"mode": "bytes", "limit": 10000},
        "base_instructions": MODEL_BASE_INSTRUCTIONS,
        "supports_image_detail_original": false,
        "comp_hash": null,
        "experimental_supported_tools": [],
        // Codex uses this to decide whether MCP tools are deferred to
        // tool_search. False is the native default and keeps MCP tools direct;
        // hosted web search is controlled by separate provider metadata.
        "supports_search_tool": false,
        "node_repl_auto_review_required": false,
        "default_reasoning_level": null,
        "supported_reasoning_levels": []
    })
}

fn expected_catalog_reference(config: &Path) -> Result<String, AppError> {
    let catalog = config
        .parent()
        .ok_or_else(|| engine("模型配置没有父目录"))?
        .join(CATALOG_FILE_NAME);
    Ok(format!(
        "model_catalog_json = \"{}\"",
        toml_string(&catalog)
    ))
}

fn validate_managed_catalog_reference(text: &str, config: &Path) -> Result<bool, AppError> {
    let expected = expected_catalog_reference(config)?;
    let mut managed = false;
    let mut seen = false;
    let mut count = 0;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == CONFIG_BEGIN {
            if managed || seen {
                return Err(engine("模型目录托管块重复，保留原配置"));
            }
            managed = true;
            seen = true;
        } else if trimmed == CONFIG_END {
            if !managed {
                return Err(engine("模型目录托管块损坏，保留原配置"));
            }
            managed = false;
        } else if managed && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if trimmed != expected {
                return Err(engine("模型目录托管块中的路径已被修改，保留原配置"));
            }
            count += 1;
        }
    }
    if managed {
        return Err(engine("模型目录托管块未闭合，保留原配置"));
    }
    if seen && count != 1 {
        return Err(engine("模型目录托管路径不明确，保留原配置"));
    }
    Ok(seen)
}

fn cleaned_config_without_external_catalog(
    text: &str,
    config: &Path,
) -> Result<(String, bool), AppError> {
    let managed = validate_managed_catalog_reference(text, config)?;
    let cleaned = remove_managed_config(text)?;
    let parsed: toml::Value = toml::from_str(cleaned.trim_start_matches('\u{feff}'))
        .map_err(|_| engine("Codex 配置无法安全解析，未修改模型目录"))?;
    if parsed.get("model_catalog_json").is_some() {
        return Err(engine(
            "检测到外部模型目录配置；已保留原配置，请先处理该配置后重试",
        ));
    }
    Ok((cleaned, managed))
}

fn has_unmanaged_catalog_key(text: &str) -> bool {
    toml::from_str::<toml::Value>(text.trim_start_matches('\u{feff}'))
        .ok()
        .is_none_or(|value| value.get("model_catalog_json").is_some())
}

fn catalog_model_ids(value: &Value) -> Result<Vec<String>, AppError> {
    if value.get("identity").and_then(Value::as_str) != Some(CATALOG_IDENTITY) {
        return Err(engine("模型目录文件不归本管理器所有，已保留原文件"));
    }
    let rows = value
        .get("models")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= 512)
        .ok_or_else(|| engine("本地模型目录格式无效，已保留原文件"))?;
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row
            .get("slug")
            .and_then(Value::as_str)
            .filter(|id| safe_identifier(id))
            .ok_or_else(|| engine("本地模型目录包含无效模型标识，已保留原文件"))?;
        ids.push(id.to_owned());
    }
    Ok(ids)
}

fn action_report(
    status: &str,
    model_ids: Vec<String>,
    message: &str,
) -> NativeModelCatalogActionReport {
    NativeModelCatalogActionReport {
        status: status.to_owned(),
        model_ids,
        default_model: None,
        restart_required: restart_required(),
        message: message.to_owned(),
        error_code: None,
        commit_state: "not_started".into(),
        proof_state: "none".into(),
        retryable: false,
        connection_fingerprint: None,
        credential_fingerprint: None,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct NativeCatalogSource {
    home: PathBuf,
    installation: Option<PathBuf>,
    version: Option<String>,
}

fn visible_native_ids(catalog: &Value) -> Vec<String> {
    catalog["models"].as_array().into_iter().flatten()
        .filter(|row| row["visibility"] == "list" && row["supported_in_api"] == true)
        .filter_map(|row| row["slug"].as_str().map(str::to_owned))
        .collect()
}

impl NativeCatalogSource {
    fn new(home: &Path, installation: Option<PathBuf>) -> Self {
        let version = installation.as_ref()
            .and_then(|root| fs::read_to_string(root.join("resources/owl-app.ini")).ok())
            .and_then(|ini| ini.lines().find_map(|line| line.trim().strip_prefix("AppVersion=").map(str::to_owned)));
        Self { home: home.to_owned(), installation, version }
    }

    fn current(home: &Path) -> Self {
        Self::new(home, usb_guard::current_usb_codex_root())
    }

    fn picker_ids(&self) -> Option<Vec<String>> {
        // Visible API models from the shipped CLI's offline `debug models`.
        // Exact version matches only. Other releases use their own verified CLI.
        let newer = match self.version.as_deref() {
            Some("26.1111.21308") => false,
            Some("26.1117.31558" | "26.1117.41037" | "26.1120.50957") => true,
            _ => {
                let prepared = PREPARED_NATIVE_CATALOG.lock().unwrap_or_else(|e| e.into_inner());
                let (_, catalog) = prepared.as_ref().filter(|(source, _)| source == self)?;
                return Some(visible_native_ids(catalog));
            }
        };
        let mut ids = Vec::new();
        if newer { ids.extend(["gpt-6.2-sol", "gpt-6.2-astra"]); }
        ids.extend(["gpt-6-astra", "gpt-6.1-sol", "gpt-6.1-terra", "gpt-6-sol", "gpt-6-luna",
            "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna", "gpt-5.5"]);
        Some(ids.into_iter().map(str::to_owned).collect())
    }
}

fn catalog_state_for_home(home: &Path) -> Result<NativeModelCatalogActionReport, AppError> {
    catalog_state_for_install(home, usb_guard::current_usb_codex_root)
}

fn catalog_state_for_install(home: &Path, install_root: impl Fn() -> Option<PathBuf>) -> Result<NativeModelCatalogActionReport, AppError> {
    let mut missing = None;
    let state = read_catalog_state(home, || {
        let source = NativeCatalogSource::new(home, install_root());
        let ids = source.picker_ids();
        if ids.is_none() && source.installation.as_ref().is_some_and(|root| root.join("resources/codex.exe").is_file()) {
            missing = Some(source);
        }
        ids
    })?;
    #[cfg(windows)]
    if let Some(source) = missing {
        // Only an unindexed version takes this path, outside the configuration lock.
        let seed = model_native_probe::native_default_catalog(&uuid::Uuid::new_v4().to_string(),
            &AtomicBool::new(false), Instant::now() + Duration::from_secs(120))
            .map_err(|e| engine(format!("读取 Codex 原生模型目录失败（{}）", e.code())))?;
        if source != NativeCatalogSource::new(home, install_root()) {
            return Err(engine("读取期间 Codex 版本已更改，请刷新模型列表"));
        }
        let ids = visible_native_ids(&seed);
        *PREPARED_NATIVE_CATALOG.lock().unwrap_or_else(|e| e.into_inner()) = Some((source, seed));
        // A managed catalog may have been added while the CLI was running.
        return read_catalog_state(home, || Some(ids));
    }
    Ok(state)
}

fn read_catalog_state(home: &Path, native_ids: impl FnOnce() -> Option<Vec<String>>) -> Result<NativeModelCatalogActionReport, AppError> {
    let _files = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let config = config_path_for(home);
    let catalog = catalog_path_for(home);
    let config_bytes = read_optional(&config)?;
    let text = config_bytes
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|_| engine("Codex 配置不是 UTF-8"))?
        .unwrap_or("");
    let (_, managed) = cleaned_config_without_external_catalog(text, &config)?;
    let document: toml::Value = toml::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| engine("Codex 配置无法解析"))?;
    let profile = super::codex_config_readback::selected_profile(&document).map_err(engine)?;
    let current = super::codex_config_readback::effective_string(&document, profile, "model").map(str::to_owned);
    let report = |ids, message| NativeModelCatalogActionReport { default_model: current.clone(), ..action_report("ok", ids, message) };
    if !managed {
        // The catalog file is inert unless the exact manager block references
        // it. Reset intentionally leaves detached files in place so an
        // external config writer or a preserved config backup can never be
        // left pointing at a path that this process deleted.
        let ids = native_ids().unwrap_or_else(|| current.iter().cloned().collect());
        return Ok(report(ids, "当前没有启用由管理器添加的上游模型，使用原生模型目录"));
    }
    let catalog_bytes = read_optional(&catalog)?;
    let Some(bytes) = catalog_bytes else {
        return Err(engine("模型目录配置存在但文件缺失；请先复位模型目录"));
    };
    let value: Value =
        serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes)).map_err(|_| engine("本地模型目录格式无效；已保留原文件"))?;
    let ids = catalog_model_ids(&value)?.into_iter().zip(value["models"].as_array().unwrap())
        .filter_map(|(id, row)| (row["visibility"] != "hide").then_some(id)).collect();
    Ok(report(ids, "已读取当前启用的上游模型目录"))
}

fn catalog_state() -> Result<NativeModelCatalogActionReport, AppError> {
    let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
    let mut report = catalog_state_for_home(&home)?;
    if !report.model_ids.iter().any(|id| id == ASTRA) && usb_guard::current_usb_codex_root().is_some() {
        preflight_usb_catalog()?;
        report = catalog_state_for_home(&home)?;
    }
    if let Some(binding) = usb_guard::authorized_account_binding().ok().flatten() {
        if let Ok(base) = provider_base(&binding.ccswitch.provider_id) {
            report.connection_fingerprint = Some(crate::app::gateway_model_probe::binding_digest(
                &binding, &base,
            ));
            report.credential_fingerprint = Some(format!(
                "sha256:{}",
                &digest_hex(binding.ccswitch.device_api_key.trim().as_bytes())[..12]
            ));
        }
    }
    Ok(report)
}

fn empty_native_catalog() -> Value {
    json!({
        "schema_version": 1,
        "fetched_at": format!("unix:{}", unix_seconds()),
        "client_version": CATALOG_CLIENT_VERSION,
        "identity": CATALOG_IDENTITY,
        "models": []
    })
}

fn validate_catalog_for_add(
    bytes: &[u8],
    model_id: &str,
    reasoning: &crate::app::gateway_model_probe::ReasoningEvidence,
) -> Result<(), AppError> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| engine("模型目录序列化结果无效；未写入"))?;
    let ids = catalog_model_ids(&value)?;
    if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
        return Err(engine("模型目录含重复标识；未写入"));
    }
    let entry = value
        .get("models")
        .and_then(Value::as_array)
        .and_then(|models| {
            models
                .iter()
                .find(|entry| entry.get("slug").and_then(Value::as_str) == Some(model_id))
        })
        .ok_or_else(|| engine("新模型未进入候选目录；未写入"))?;
    if entry.get("default_reasoning_level").and_then(Value::as_str)
        != Some(reasoning.default_effort.as_str())
    {
        return Err(engine("新模型默认思考档位与探测结果不一致；未写入"));
    }
    let levels = entry
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .ok_or_else(|| engine("新模型缺少已验证的思考档位；未写入"))?;
    let stored = levels
        .iter()
        .filter_map(|level| level.get("effort").and_then(Value::as_str))
        .collect::<Vec<_>>();
    let expected =
        crate::app::gateway_model_probe::canonical_reasoning_efforts(model_id, &reasoning.efforts);
    if stored.len() != expected.len()
        || !expected
            .iter()
            .all(|effort| stored.contains(&effort.as_str()))
    {
        return Err(engine("新模型思考档位与探测结果不一致；未写入"));
    }
    Ok(())
}

fn validated_catalog_candidate<V>(
    bytes: &[u8],
    validate_catalog: &V,
) -> Result<(Vec<u8>, Vec<String>), AppError>
where
    V: Fn(&[u8]) -> Result<(), AppError>,
{
    let normalized = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if normalized.len() > CATALOG_LIMIT {
        return Err(engine("模型目录超过本地大小限制"));
    }
    let mut value: Value =
        serde_json::from_slice(normalized).map_err(|_| engine("管理器模型目录不是有效 JSON"))?;
    let ids = catalog_model_ids(&value)?;
    let unique: BTreeSet<_> = ids.iter().collect();
    if unique.len() != ids.len() {
        return Err(engine("管理器模型目录包含重复模型标识"));
    }
    if ids.is_empty() {
        return Err(engine("管理器模型目录没有可用模型"));
    }
    let migrated = normalize_legacy_model_entries(&mut value)?;
    let normalized = if migrated {
        serde_json::to_vec_pretty(&value).map_err(|_| engine("模型目录迁移失败；原文件已保留"))?
    } else {
        normalized.to_vec()
    };
    validate_catalog(&normalized)?;
    Ok((normalized, ids))
}

// Generated by tools/build-usb-astra-seed.py from offline vendor CLI output.
// The original 50957 rows include hidden review models as well as visible ones.
fn bundled_rows(name: &str) -> Result<Value, AppError> {
    let data = include_bytes!("bundled_astra.zip");
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(data.as_slice()))
        .map_err(|_| engine("无法读取随包模型目录"))?;
    let entry = zip
        .by_name(name)
        .map_err(|_| engine("随包模型目录不完整"))?;
    serde_json::from_reader(entry).map_err(|_| engine("随包模型条目无效"))
}

fn seed_astra(
    home: &Path,
    root: &Path,
    config_bytes: &[u8],
    mark: impl Fn() -> Result<(), AppError>,
) -> Result<bool, AppError> {
    let text = std::str::from_utf8(config_bytes).map_err(|_| engine("Codex 配置不是 UTF-8"))?;
    if has_unmanaged_catalog_key(text)
        || NativeCatalogSource::new(home, Some(root.to_owned()))
            .version
            .as_deref()
            != Some("26.1120.50957")
    {
        return Ok(false);
    }
    ensure_reset_not_pending(home)?;
    let config = config_path_for(home);
    let catalog = catalog_path_for(home);
    let original = read_optional(&catalog)?;
    // A detached custom catalog must never be reactivated. Reset leaves an empty file.
    let mut seed = empty_native_catalog();
    seed["models"] = bundled_rows("50957.json")?;
    let rows = seed["models"]
        .as_array_mut()
        .ok_or_else(|| engine("Codex 原生模型列表无效"))?;
    rows.push(bundled_rows("astra.json")?);
    if let Some(bytes) = &original {
        // Also allow resuming after power loss between the two writes.
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return Ok(false);
        };
        if !catalog_model_ids(&value)
            .is_ok_and(|ids| ids.is_empty() || value["models"] == seed["models"])
        {
            return Ok(false);
        }
    }
    let raw = serde_json::to_vec(&seed).map_err(|_| engine("模型目录序列化失败"))?;
    let merged = merged_config(text, &catalog)?;
    let unchanged = || {
        if read_optional(&config)?.as_deref() != Some(config_bytes) {
            return Err(engine("Codex 配置已变化，请重试"));
        }
        Ok(())
    };
    unchanged()?;
    if read_optional(&catalog)? != original {
        return Err(engine("模型目录已变化，请重试"));
    }
    mark()?;
    atomic_file::write_atomic_preserving_backup(&catalog, &raw)
        .map_err(|_| engine("未能写入默认模型目录"))?;
    let result = unchanged().and_then(|_| {
        atomic_file::write_atomic_preserving_backup(&config, merged.as_bytes())
            .map_err(|_| engine("未能启用默认模型目录"))
    });
    if result.is_err() && read_optional(&catalog)?.as_deref() == Some(raw.as_slice()) {
        if let Some(bytes) = original {
            let _ = atomic_file::write_atomic_preserving_backup(&catalog, &bytes);
        } else {
            let _ = fs::remove_file(&catalog);
        }
    }
    result.map(|_| true)
}

fn with_bundled_defaults(bytes: Vec<u8>, include_astra: bool) -> Result<Vec<u8>, AppError> {
    let mut value: Value =
        serde_json::from_slice(&bytes).map_err(|_| engine("管理器模型目录不是有效 JSON"))?;
    let ids = catalog_model_ids(&value)?;
    let terra_missing = !ids.iter().any(|id| id == "gpt-6.1-terra");
    let astra_missing = include_astra && !ids.iter().any(|id| id == ASTRA);
    if !terra_missing && !astra_missing {
        return Ok(bytes);
    }
    // model_catalog_json replaces Codex's built-in list. An older manager-owned
    // snapshot would otherwise hide Terra even after the runtime is upgraded.
    // Keep existing entries (including deliberate overrides) and user selection.
    let rows = value["models"].as_array_mut().unwrap();
    if terra_missing {
        rows.push(serde_json::from_str(include_str!("bundled_gpt_6_1_terra.json"))
            .map_err(|_| engine("随包 Terra 模型条目无效；原模型目录已保留"))?);
    }
    if astra_missing { rows.push(bundled_rows("astra.json")?); }
    catalog_model_ids(&value)?;
    let normalized =
        serde_json::to_vec_pretty(&value).map_err(|_| engine("模型目录迁移失败；原文件已保留"))?;
    if normalized.len() > CATALOG_LIMIT {
        return Err(engine("模型目录超过本地大小限制"));
    }
    Ok(normalized)
}

/// Repair the exact legacy shape emitted by earlier manager builds. This is
/// intentionally limited to manager-owned catalogs: unknown values are
/// preserved and rejected rather than guessed at.
fn normalize_legacy_model_entries(catalog: &mut Value) -> Result<bool, AppError> {
    let rows = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| engine("本地模型目录格式无效，已保留原文件"))?;
    let mut changed = false;
    for row in rows {
        let entry = row
            .as_object_mut()
            .ok_or_else(|| engine("模型目录包含无效条目，已保留原文件"))?;

        // Match before the schema repairs below can supply missing fields.
        // Existing include_* switches may be deliberate user choices.
        if entry.get("description").and_then(Value::as_str) == Some(LEGACY_MODEL_DESCRIPTION)
            && entry.get("base_instructions").and_then(Value::as_str)
                == Some(LEGACY_MODEL_BASE_INSTRUCTIONS)
            && entry.get("input_modalities") == Some(&json!(["text"]))
            && !entry.contains_key("model_messages")
        {
            entry.remove("input_modalities");
            // Earlier manager-generated entries explicitly disabled Node REPL.
            // Codex defaults this field to false; remove only that known value
            // from the exact legacy template matched above.
            if entry.get("node_repl_disabled").and_then(Value::as_bool) == Some(true) {
                entry.remove("node_repl_disabled");
            }
            entry.insert(
                "description".into(),
                Value::String(MODEL_DESCRIPTION.into()),
            );
            entry.insert(
                "base_instructions".into(),
                Value::String(MODEL_BASE_INSTRUCTIONS.into()),
            );
            changed = true;
        }

        for key in [
            "default_reasoning_summary",
            "web_search_tool_type",
            "effective_context_window_percent",
        ] {
            if entry.get(key).is_some_and(Value::is_null) {
                entry.remove(key);
                changed = true;
            }
        }

        match entry.get("truncation_policy") {
            None | Some(Value::Null) => {
                entry.insert(
                    "truncation_policy".into(),
                    json!({"mode": "bytes", "limit": 10000}),
                );
                changed = true;
            }
            Some(Value::Object(policy))
                if matches!(
                    policy.get("mode").and_then(Value::as_str),
                    Some("bytes" | "tokens")
                ) && policy
                    .get("limit")
                    .and_then(Value::as_u64)
                    .is_some_and(|limit| limit > 0) => {}
            _ => return Err(engine("模型目录的截断策略无法安全修复；原文件已保留")),
        }

        let has_instructions = entry
            .get("base_instructions")
            .and_then(Value::as_str)
            .is_some()
            || entry
                .get("model_messages")
                .and_then(|messages| messages.get("instructions_template"))
                .and_then(Value::as_str)
                .is_some();
        if !has_instructions {
            if entry.get("base_instructions").is_some()
                || entry
                    .get("model_messages")
                    .and_then(|messages| messages.get("instructions_template"))
                    .is_some()
            {
                return Err(engine("模型目录的系统指令无法安全修复；原文件已保留"));
            }
            entry.insert(
                "base_instructions".into(),
                Value::String(LEGACY_FALLBACK_MODEL_BASE_INSTRUCTIONS.into()),
            );
            changed = true;
        }

        for (key, is_valid) in [
            (
                "default_reasoning_summary",
                entry
                    .get("default_reasoning_summary")
                    .is_none_or(Value::is_string),
            ),
            (
                "web_search_tool_type",
                entry
                    .get("web_search_tool_type")
                    .is_none_or(Value::is_string),
            ),
            (
                "effective_context_window_percent",
                entry
                    .get("effective_context_window_percent")
                    .is_none_or(Value::is_u64),
            ),
        ] {
            if !is_valid {
                return Err(engine(format!("模型目录字段 {key} 类型无效；原文件已保留")));
            }
        }
    }
    Ok(changed)
}

fn ensure_managed_config_unchanged(config: &Path, snapshot: &[u8]) -> Result<(), AppError> {
    if read_optional(config)?.as_deref() != Some(snapshot) {
        return Err(engine(
            "Codex 配置在模型目录校验期间发生变化；未修改文件，请重新点击启动",
        ));
    }
    let text = std::str::from_utf8(snapshot)
        .map_err(|_| engine("Codex 配置不是 UTF-8；未修改模型目录"))?;
    let (_, managed) = cleaned_config_without_external_catalog(text, config)?;
    if !managed {
        return Err(engine(
            "模型目录配置已不再由安装器管理；未修改目录，请重新点击启动",
        ));
    }
    Ok(())
}

#[cfg(test)]
fn preflight_managed_catalog_at_home<V>(home: &Path, validate_catalog: V) -> Result<bool, AppError>
where
    V: Fn(&[u8]) -> Result<(), AppError>,
{
    preflight_managed_catalog_at_home_with_reload(home, validate_catalog, || Ok(()))
}

fn preflight_managed_catalog_at_home_with_reload<V, M>(
    home: &Path,
    validate_catalog: V,
    mark_reload: M,
) -> Result<bool, AppError>
where
    V: Fn(&[u8]) -> Result<(), AppError>,
    M: Fn() -> Result<(), AppError>,
{
    preflight_managed_catalog_at_home_with_reload_and_lock(
        home,
        validate_catalog,
        mark_reload,
        usb_guard::current_usb_codex_root().as_deref(),
        model_selection_client::lock_configuration,
    )
}

fn preflight_managed_catalog_at_home_with_reload_and_lock<V, M, L>(
    home: &Path,
    validate_catalog: V,
    mark_reload: M,
    usb_root: Option<&Path>,
    acquire_configuration_lock: L,
) -> Result<bool, AppError>
where
    V: Fn(&[u8]) -> Result<(), AppError>,
    M: Fn() -> Result<(), AppError>,
    L: FnOnce() -> Result<model_selection_client::ConfigurationLock, &'static str>,
{
    let _files = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _process_lock = acquire_configuration_lock()
        .map_err(|_| AppError::Busy("另一个 Codex 配置操作正在进行，请稍后重试启动".into()))?;
    let config = config_path_for(home);
    let catalog = catalog_path_for(home);
    let Some(config_bytes) = read_optional(&config)? else {
        return Ok(false);
    };
    let config_text = std::str::from_utf8(&config_bytes)
        .map_err(|_| engine("Codex 配置不是 UTF-8；未修改模型目录"))?;
    if !config_text.contains(CONFIG_BEGIN) && !config_text.contains(CONFIG_END) {
        return match usb_root {
            Some(root) => seed_astra(home, root, &config_bytes, mark_reload),
            None => Ok(false),
        };
    }
    let (_, managed) = cleaned_config_without_external_catalog(config_text, &config)?;
    if !managed {
        return Ok(false);
    }

    regular_or_absent(&catalog)?;
    let catalog_backup = atomic_file::backup_path(&catalog);
    regular_or_absent(&catalog_backup)?;
    let config_snapshot = config_bytes;
    let current_snapshot = read_optional(&catalog)?;
    let backup_snapshot = read_optional(&catalog_backup)?;
    let current_valid = current_snapshot
        .as_deref()
        .and_then(|bytes| validated_catalog_candidate(bytes, &validate_catalog).ok());

    if let Some((normalized, ids)) = current_valid {
        // A failed addition is not corruption: never restore an older backup
        // over a valid current catalogue merely because this addition failed.
        let normalized = if ids.iter().any(|id| id == "gpt-6.1-terra")
            && (usb_root.is_none() || ids.iter().any(|id| id == ASTRA))
        {
            normalized
        } else {
            with_bundled_defaults(normalized, usb_root.is_some())?
        };
        ensure_managed_config_unchanged(&config, &config_snapshot)?;
        if read_optional(&catalog)? != current_snapshot {
            return Err(engine("模型目录在校验期间发生变化；请重新点击启动"));
        }
        if current_snapshot.as_deref() != Some(normalized.as_slice()) {
            if read_optional(&catalog_backup)? != backup_snapshot {
                return Err(engine("模型目录备份在校验期间发生变化；请重新点击启动"));
            }
            mark_reload()?;
            let write = if backup_snapshot
                .as_deref()
                .is_some_and(|bytes| !owned_json_bytes(bytes, CATALOG_IDENTITY))
            {
                // Never let the normal rotating writer delete a file that is
                // not positively identified as a manager-owned backup.
                atomic_file::write_atomic_preserving_backup(&catalog, &normalized)
            } else {
                atomic_file::write_atomic(&catalog, &normalized)
            };
            write.map_err(|_| engine("模型目录迁移未完成；原目录已保留在备份中"))?;
            if read_optional(&catalog)?.as_deref() != Some(normalized.as_slice()) {
                return Err(engine("模型目录迁移回读不一致；请重试启动"));
            }
            log::info!("normalized validated manager-owned model catalog before USB launch");
        }
        return Ok(true);
    }

    let Some(backup_bytes) = backup_snapshot.as_deref() else {
        return Err(engine(
            "本地模型目录格式无效，且没有可用的管理器备份；请在模型管理中复位后重新添加",
        ));
    };
    let (normalized_backup, _) = validated_catalog_candidate(backup_bytes, &validate_catalog)
        .map_err(|_| {
            engine("当前模型目录和备份均未通过本地目录校验；未修改文件，请复位模型目录")
        })?;
    let normalized_backup = with_bundled_defaults(normalized_backup, usb_root.is_some())?;
    if read_optional(&catalog)? != current_snapshot
        || read_optional(&catalog_backup)? != backup_snapshot
    {
        return Err(engine("模型目录在恢复前发生变化；请重新点击启动"));
    }
    ensure_managed_config_unchanged(&config, &config_snapshot)?;
    mark_reload()?;
    // Preserve the known-good .bak while atomically replacing the rejected
    // current file. `write_atomic` would rotate/delete the backup source.
    atomic_file::write_atomic_preserving_backup(&catalog, &normalized_backup)
        .map_err(|_| engine("已验证备份恢复失败；保留原文件，请重试启动"))?;
    if read_optional(&catalog)?.as_deref() != Some(normalized_backup.as_slice()) {
        return Err(engine("恢复后的模型目录回读不一致；请重试启动"));
    }
    log::warn!("restored manager-owned model catalog from a locally validated backup");
    Ok(true)
}

pub(crate) fn preflight_usb_catalog() -> Result<(), AppError> {
    let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
    // Startup validation is intentionally local and bounded. Launching the
    // Codex runtime here made every USB start spawn a second heavyweight
    // process, and the CLI's debug output is not a stable import contract.
    preflight_managed_catalog_at_home_with_reload(&home, |_| Ok(()), mark_restart_required)?;
    Ok(())
}

/// Prepare all first-import-only local prerequisites before the UI sends any
/// paid reasoning probes. The native catalog is cached in memory so Add never
/// has to launch Codex after an upstream effort has already passed.
fn prepare_model_add(
    request_id: &str,
    model_id: &str,
) -> Result<NativeModelCatalogActionReport, AppError> {
    if !safe_identifier(request_id) || !safe_identifier(model_id) {
        return Err(engine("模型添加准备请求无效"));
    }
    let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
    let _files = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _process_lock = model_selection_client::lock_configuration()
        .map_err(|_| AppError::Busy("另一个 Codex 配置操作正在进行，请稍后重试模型添加".into()))?;
    ensure_reset_not_pending(&home)?;

    let config = config_path_for(&home);
    let config_backup = atomic_file::backup_path(&config);
    let catalog = catalog_path_for(&home);
    let catalog_backup = atomic_file::backup_path(&catalog);
    regular_or_absent(&config)?;
    regular_or_absent(&config_backup)?;
    regular_or_absent(&catalog)?;
    regular_or_absent(&catalog_backup)?;
    if catalog_backup.exists() && !owned_json(&catalog_backup, CATALOG_IDENTITY) {
        return Err(engine("模型目录备份不归本管理器所有，未覆盖"));
    }

    let config_snapshot = read_optional(&config)?;
    let config_backup_snapshot = read_optional(&config_backup)?;
    let catalog_backup_snapshot = read_optional(&catalog_backup)?;
    let config_text = config_snapshot
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|_| engine("Codex 配置不是 UTF-8，未发送思考档位探测"))?
        .unwrap_or("");
    let (cleaned_config, managed) = cleaned_config_without_external_catalog(config_text, &config)?;

    let catalog_bytes = read_optional(&catalog)?;
    let needs_seed = match catalog_bytes.as_deref() {
        Some(bytes) => {
            if bytes.len() > CATALOG_LIMIT {
                return Err(engine("本地模型目录超过大小限制；未发送思考档位探测"));
            }
            let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let mut value: Value = serde_json::from_slice(bytes)
                .map_err(|_| engine("本地模型目录格式无效；请先复位模型目录"))?;
            if value.get("identity").and_then(Value::as_str) != Some(CATALOG_IDENTITY) {
                return Err(engine("模型目录不归本管理器所有；未发送思考档位探测"));
            }
            normalize_legacy_model_entries(&mut value).map_err(|error| {
                engine(format!("模型目录需要先修复，未发送思考档位探测：{error}"))
            })?;
            let ids = catalog_model_ids(&value)?;
            if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
                return Err(engine("模型目录包含重复模型标识；请先复位模型目录"));
            }
            if ids.iter().any(|id| id == model_id) {
                if managed {
                    return Ok(action_report(
                        "already_added",
                        ids,
                        "该模型已在 Codex 目录中",
                    ));
                }
                reattach_detached_catalog(
                    &config,
                    &catalog,
                    &cleaned_config,
                    config_snapshot.as_deref(),
                    config_backup_snapshot.as_deref(),
                    catalog_bytes.as_deref(),
                    catalog_backup_snapshot.as_deref(),
                    || Ok(()),
                )?;
                let mut report = action_report(
                    "applied_restart_pending",
                    ids,
                    "已重新启用现有模型目录；重启 Codex 后生效",
                );
                if mark_restart_required().is_err() {
                    report.message =
                        "现有模型目录已重新启用，但重载标记写入失败；请手动重启 Codex".into();
                }
                return Ok(report);
            }
            if !ids.is_empty() {
                return Ok(action_report("ready", ids, "模型目录已就绪"));
            }
            if managed {
                return Err(engine(
                    "当前启用的管理器模型目录为空；请先恢复默认模型后再添加",
                ));
            }
            true
        }
        None if managed => {
            return Err(engine(
                "Codex 已引用管理器模型目录但目录文件缺失；请先恢复默认模型",
            ));
        }
        None => true,
    };

    if !needs_seed {
        return Ok(action_report("ready", Vec::new(), "模型目录已就绪"));
    }
    let source = NativeCatalogSource::current(&home);
    if let Some((prepared_source, seed)) = PREPARED_NATIVE_CATALOG
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
    {
        if prepared_source == &source {
            return Ok(action_report(
                "ready",
                catalog_model_ids(seed)?,
                "Codex 默认模型目录已准备",
            ));
        }
    }

    #[cfg(windows)]
    {
        // Do not hold the shared Codex configuration locks while the bundled
        // CLI extracts and prints its native model catalogue.
        drop(_process_lock);
        drop(_files);
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(10 * 60);
        let seed = model_native_probe::native_default_catalog(request_id, &cancelled, deadline)
            .map_err(|error| engine(format!("准备 Codex 默认模型目录失败（{}）", error.code())))?;
        let ids = catalog_model_ids(&seed)?;
        if ids.is_empty() || ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
            return Err(engine(
                "Codex 默认模型目录为空或含重复标识；未发送思考档位探测",
            ));
        }
        let _files = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _process_lock = model_selection_client::lock_configuration()
            .map_err(|_| AppError::Busy("Codex 配置操作正在进行；未发送思考档位探测".into()))?;
        ensure_reset_not_pending(&home)?;
        if source != NativeCatalogSource::current(&home)
            || read_optional(&config)? != config_snapshot
            || read_optional(&config_backup)? != config_backup_snapshot
            || read_optional(&catalog)? != catalog_bytes
            || read_optional(&catalog_backup)? != catalog_backup_snapshot
        {
            return Err(engine(
                "Codex 配置在准备期间发生变化；未发送思考档位探测，请重试",
            ));
        }
        *PREPARED_NATIVE_CATALOG
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((source, seed));
        Ok(action_report("ready", ids, "Codex 默认模型目录已准备"))
    }
    #[cfg(not(windows))]
    {
        let _ = request_id;
        Err(engine(
            "当前平台无法准备 Codex 默认模型目录；未发送思考档位探测",
        ))
    }
}

fn prepared_native_catalog(home: &Path) -> Result<Value, AppError> {
    let source = NativeCatalogSource::current(home);
    PREPARED_NATIVE_CATALOG
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .filter(|(prepared_source, _)| prepared_source == &source)
        .map(|(_, catalog)| catalog.clone())
        .ok_or_else(|| engine("本地目录未在上游探测前准备；未执行添加"))
}

pub(crate) fn add_tested_model_to_catalog(
    request_id: &str,
    model_id: &str,
    owner: Option<&str>,
    cancelled: &AtomicBool,
    reasoning: &crate::app::gateway_model_probe::ReasoningEvidence,
    consume_proof: impl FnOnce() -> Result<(), AppError>,
    stage: &std::sync::atomic::AtomicU8,
) -> Result<NativeModelCatalogActionReport, AppError> {
    let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
    add_tested_model_files_with_reasoning(
        &home,
        model_id,
        owner,
        reasoning,
        cancelled,
        || Ok(true),
        || {
            stage.store(1, AtomicOrdering::Release);
            prepared_native_catalog(&home)
        },
        |bytes| {
            stage.store(2, AtomicOrdering::Release);
            validate_catalog_for_add(bytes, model_id, reasoning)
        },
        consume_proof,
        || crate::app::gateway_model_probe::mark_catalog_commit_started(request_id),
        mark_restart_required,
    )
}

#[cfg(test)]
pub(crate) fn add_tested_model_files<F, C, M>(
    home: &Path,
    model_id: &str,
    owner: Option<&str>,
    cancelled: &AtomicBool,
    is_current: F,
    mark_commit: C,
    mark_restart: M,
) -> Result<NativeModelCatalogActionReport, AppError>
where
    F: Fn() -> Result<bool, AppError>,
    C: Fn(),
    M: Fn() -> Result<(), AppError>,
{
    add_tested_model_files_with_validator(
        home,
        model_id,
        owner,
        cancelled,
        is_current,
        || Ok(empty_native_catalog()),
        |_| Ok(()),
        mark_commit,
        mark_restart,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn add_tested_model_files_with_validator<F, I, V, C, M>(
    home: &Path,
    model_id: &str,
    owner: Option<&str>,
    cancelled: &AtomicBool,
    is_current: F,
    initial_catalog: I,
    validate_catalog: V,
    mark_commit: C,
    mark_restart: M,
) -> Result<NativeModelCatalogActionReport, AppError>
where
    F: Fn() -> Result<bool, AppError>,
    I: FnOnce() -> Result<Value, AppError>,
    V: Fn(&[u8]) -> Result<(), AppError>,
    C: Fn(),
    M: Fn() -> Result<(), AppError>,
{
    add_tested_model_files_with_reasoning(
        home,
        model_id,
        owner,
        &crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into()],
            default_effort: "medium".into(),
        },
        cancelled,
        is_current,
        initial_catalog,
        validate_catalog,
        || Ok(()),
        mark_commit,
        mark_restart,
    )
}

#[allow(clippy::too_many_arguments)]
fn add_tested_model_files_with_reasoning<F, I, V, C, M>(
    home: &Path,
    model_id: &str,
    owner: Option<&str>,
    reasoning: &crate::app::gateway_model_probe::ReasoningEvidence,
    cancelled: &AtomicBool,
    is_current: F,
    initial_catalog: I,
    validate_catalog: V,
    consume_proof: impl FnOnce() -> Result<(), AppError>,
    mark_commit: C,
    mark_restart: M,
) -> Result<NativeModelCatalogActionReport, AppError>
where
    F: Fn() -> Result<bool, AppError>,
    I: FnOnce() -> Result<Value, AppError>,
    V: Fn(&[u8]) -> Result<(), AppError>,
    C: Fn(),
    M: Fn() -> Result<(), AppError>,
{
    if !safe_identifier(model_id) || owner.is_some_and(|value| !safe_identifier(value)) {
        return Err(engine("已测试模型的标识无效，未写入目录"));
    }
    let canonical_efforts =
        crate::app::gateway_model_probe::canonical_reasoning_efforts(model_id, &reasoning.efforts);
    if reasoning.efforts.is_empty()
        || canonical_efforts != reasoning.efforts
        || !reasoning.efforts.contains(&reasoning.default_effort)
    {
        return Err(engine("思考档位证据无效；未写入目录"));
    }
    let _files = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _process_lock = model_selection_client::lock_configuration()
        .map_err(|_| AppError::Busy("另一个 Codex 配置操作正在进行，请稍后重试模型添加".into()))?;
    ensure_reset_not_pending(home)?;
    if cancelled.load(AtomicOrdering::Acquire) {
        return Err(engine("模型添加已取消；未修改 Codex 目录"));
    }
    if !is_current()? {
        return Err(engine("USB 账户绑定已变化；请重新发现并测试模型"));
    }
    let config = config_path_for(home);
    let catalog = catalog_path_for(home);
    regular_or_absent(&catalog)?;
    regular_or_absent(&config)?;
    let catalog_backup = atomic_file::backup_path(&catalog);
    let config_backup = atomic_file::backup_path(&config);
    regular_or_absent(&catalog_backup)?;
    regular_or_absent(&config_backup)?;
    if catalog_backup.exists() && !owned_json(&catalog_backup, CATALOG_IDENTITY) {
        return Err(engine("模型目录备份不归本管理器所有，未覆盖"));
    }

    let config_snapshot = read_optional(&config)?;
    let config_backup_snapshot = read_optional(&config_backup)?;
    let catalog_backup_snapshot = read_optional(&catalog_backup)?;
    let config_text = config_snapshot
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|_| engine("Codex 配置不是 UTF-8，模型未添加"))?
        .unwrap_or("");
    let (cleaned_config, managed) = cleaned_config_without_external_catalog(config_text, &config)?;
    let catalog_snapshot = read_optional(&catalog)?;
    let mut catalog_value = match catalog_snapshot.as_deref() {
        Some(bytes) => {
            let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let value: Value = serde_json::from_slice(bytes)
                .map_err(|_| engine("本地模型目录格式无效；请先复位模型目录"))?;
            if value.get("identity").and_then(Value::as_str) != Some(CATALOG_IDENTITY) {
                return Err(engine("模型目录不归本管理器所有；未写入，请先复位模型目录"));
            }
            let ids = catalog_model_ids(&value)?;
            if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
                return Err(engine("模型目录包含重复模型标识；未写入，请先复位模型目录"));
            }
            if ids.is_empty() {
                if managed {
                    return Err(engine(
                        "当前启用的管理器模型目录为空；未写入，请先恢复默认模型后再添加",
                    ));
                }
                // Reset intentionally leaves an empty, manager-owned file so
                // old config backups never point at a deleted path. Treat
                // that empty detached file as a reset marker and reseed from
                // the current Codex defaults before the next Add.
                initial_catalog()?
            } else {
                // Add is always additive for a valid manager-owned catalog,
                // including a catalog whose config reference was detached by an
                // interrupted/manual config edit. Only Reset empties this list.
                value
            }
        }
        None if managed => {
            return Err(engine(
                "Codex 已引用管理器模型目录但目录文件缺失；未重建或覆盖，请先恢复默认模型",
            ));
        }
        None => initial_catalog()?,
    };
    normalize_legacy_model_entries(&mut catalog_value)?;
    let existing_ids = catalog_model_ids(&catalog_value)?;
    let models = catalog_value
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| engine("本地模型目录格式无效；请先复位模型目录"))?;
    let supported = crate::app::gateway_model_probe::canonical_reasoning_efforts(
        model_id,
        &reasoning.efforts,
    )
    .iter()
    .map(|effort| json!({"effort":effort,"description":format!("{effort} reasoning effort")}))
    .collect::<Vec<_>>();
    if models
        .iter()
        .any(|entry| entry.get("slug").and_then(Value::as_str) == Some(model_id))
    {
        if managed {
            consume_proof()?;
            return Ok(action_report(
                "already_added",
                existing_ids,
                "该模型已在 Codex 目录中",
            ));
        }
        if !is_current()?
            || read_optional(&config)? != config_snapshot
            || read_optional(&config_backup)? != config_backup_snapshot
            || read_optional(&catalog)? != catalog_snapshot
            || read_optional(&catalog_backup)? != catalog_backup_snapshot
            || cancelled.load(AtomicOrdering::Acquire)
        {
            return Err(AppError::Busy(
                "配置或账户在写入前已变化；未覆盖其他修改".into(),
            ));
        }
        reattach_detached_catalog(
            &config,
            &catalog,
            &cleaned_config,
            config_snapshot.as_deref(),
            config_backup_snapshot.as_deref(),
            catalog_snapshot.as_deref(),
            catalog_backup_snapshot.as_deref(),
            || {
                consume_proof()?;
                mark_commit();
                Ok(())
            },
        )?;
        let message = if mark_restart().is_err() {
            "现有模型目录已重新启用，但重载标记写入失败；请手动重启 Codex"
        } else {
            "现有模型目录已重新启用；重启 Codex 后生效"
        };
        return Ok(action_report(
            "applied_restart_pending",
            existing_ids,
            message,
        ));
    }
    let mut entry = conservative_tested_model_entry(model_id, owner, models.len() + 1);
    entry["default_reasoning_level"] = json!(reasoning.default_effort);
    entry["supported_reasoning_levels"] = json!(supported);
    models.push(entry);
    let resulting_ids = catalog_model_ids(&catalog_value)?;
    let catalog_bytes =
        serde_json::to_vec_pretty(&catalog_value).map_err(|_| engine("模型目录序列化失败"))?;
    if catalog_bytes.len() > CATALOG_LIMIT {
        return Err(engine("模型目录超过本地大小限制"));
    }
    if catalog_bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err(engine("模型目录序列化结果包含 UTF-8 BOM；已阻止写入"));
    }
    validate_catalog(&catalog_bytes)?;
    let merged = if managed {
        None
    } else {
        Some(merged_config(&cleaned_config, &catalog)?)
    };
    if !is_current()?
        || read_optional(&config)? != config_snapshot
        || read_optional(&config_backup)? != config_backup_snapshot
        || read_optional(&catalog)? != catalog_snapshot
        || read_optional(&catalog_backup)? != catalog_backup_snapshot
        || cancelled.load(AtomicOrdering::Acquire)
    {
        return Err(AppError::Busy(
            "配置或账户在写入前已变化；未覆盖其他修改".into(),
        ));
    }
    if cancelled.load(AtomicOrdering::Acquire) {
        return Err(engine("模型添加已取消；未修改 Codex 目录"));
    }
    // Proof consumption linearizes under FILE_LOCK after all local snapshots,
    // account binding and candidate catalog validation succeeded, but before
    // the first atomic write. Precommit failures therefore leave the proof
    // available for a bounded retry.
    consume_proof()?;
    mark_commit();
    atomic_file::write_atomic(&catalog, &catalog_bytes).map_err(|error| {
        log::warn!("model catalog atomic write failed: {error}");
        if cfg!(test) {
            engine(format!(
                "模型目录写入未完成；请重新读取状态后再试（{error}）"
            ))
        } else {
            engine("模型目录写入未完成；请重新读取状态后再试")
        }
    })?;
    if let Some(merged) = merged {
        if atomic_file::write_atomic_preserving_backup(&config, merged.as_bytes()).is_err() {
            let current = read_optional(&catalog).ok().flatten();
            let safe_to_remove = current.as_deref() == Some(catalog_bytes.as_slice());
            let restored = if safe_to_remove {
                match catalog_snapshot.as_deref() {
                    Some(previous) => {
                        let main_restored =
                            atomic_file::write_atomic_preserving_backup(&catalog, previous).is_ok()
                                && read_optional(&catalog).ok().flatten().as_deref()
                                    == Some(previous);
                        let backup_restored = match catalog_backup_snapshot.as_deref() {
                            Some(previous_backup) => {
                                atomic_file::write_atomic_preserving_backup(
                                    &catalog_backup,
                                    previous_backup,
                                )
                                .is_ok()
                                    && read_optional(&catalog_backup).ok().flatten().as_deref()
                                        == Some(previous_backup)
                            }
                            None => {
                                let _ = fs::remove_file(&catalog_backup);
                                read_optional(&catalog_backup).ok().flatten().is_none()
                            }
                        };
                        main_restored && backup_restored
                    }
                    None => {
                        fs::remove_file(&catalog).is_ok()
                            && read_optional(&catalog).ok().flatten().is_none()
                    }
                }
            } else {
                false
            };
            if restored {
                return Err(engine(
                    "Codex 配置写入失败；未启用新模型，已恢复添加前的模型目录",
                ));
            }
            return Ok(action_report(
                "cleanup_pending",
                catalog_model_ids(&catalog_value).unwrap_or_default(),
                "Codex 配置写入失败；原模型目录恢复待检查，已保留可恢复文件",
            ));
        }
    }
    // Keep a known-good manager-owned recovery point after the first real
    // catalog commit too. The atomic writer's first backup can be an empty
    // bootstrap catalog, which is not a usable rollback candidate.
    if let Err(error) = atomic_file::write_atomic_preserving_backup(&catalog_backup, &catalog_bytes)
    {
        log::warn!("could not refresh validated model catalog recovery point: {error}");
    }
    if mark_restart().is_err() {
        return Ok(action_report(
            "applied_restart_pending",
            resulting_ids,
            "模型已加入；重载标记未写入，请手动重启 Codex 后检查",
        ));
    }
    Ok(action_report(
        "applied_restart_pending",
        resulting_ids,
        "模型已加入 Codex 菜单；重启 Codex 后生效",
    ))
}

fn reset_pending_path(home: &Path) -> PathBuf {
    home.join(RESET_PENDING_FILE_NAME)
}

fn ensure_reset_not_pending(home: &Path) -> Result<(), AppError> {
    let marker = reset_pending_path(home);
    let backup = atomic_file::backup_path(&marker);
    regular_or_absent(&marker)?;
    regular_or_absent(&backup)?;
    let marker_bytes = read_optional(&marker)?;
    let backup_bytes = read_optional(&backup)?;
    if backup_bytes.is_some() {
        return Err(engine(
            "模型目录恢复状态需要先完成恢复默认；为避免恢复旧模型，已暂停添加",
        ));
    }
    match marker_bytes {
        None => Ok(()),
        Some(bytes) if bytes == RESET_PENDING_CONTENTS => Err(engine(
            "恢复默认尚未完成；请再次执行恢复默认后再添加模型，避免重新启用已清除的模型",
        )),
        Some(_) => Err(engine(
            "模型目录恢复标记损坏或归属不明；为避免恢复旧模型，已暂停添加",
        )),
    }
}

const DEFAULTS_FILE: &str = "codex-usb-model-defaults.json";

#[derive(Serialize, Deserialize)]
struct ModelPreference {
    original: Option<String>,
    applied: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<String>,
}

impl ModelPreference {
    fn owns(&self, current: Option<&str>) -> bool {
        current.is_some_and(|id| self.applied == id || self.previous.as_deref() == Some(id))
    }
}

type Preferences = BTreeMap<String, ModelPreference>;

fn preferences(home: &Path) -> Result<Preferences, AppError> {
    read_optional(&home.join(DEFAULTS_FILE))?.map_or(Ok(Preferences::new()), |bytes|
        serde_json::from_slice(&bytes).map_err(|_| engine("无法读取原有模型偏好记录")))
}

fn preference_scope(text: &str) -> Result<(toml_edit::Document, String), AppError> {
    let doc = text.trim_start_matches('\u{feff}').parse::<toml_edit::Document>().map_err(|_| engine("Codex 配置无法解析"))?;
    let name = match doc.get("profile") {
        None => String::new(),
        Some(value) => value.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| engine("活动 profile 无效"))?.trim().to_owned()
    };
    if !name.is_empty() && doc.get("profiles").and_then(|p| p.get(&name)).and_then(|p| p.as_table_like()).is_none() {
        return Err(engine("活动 profile 不存在"));
    }
    Ok((doc, name))
}

fn preference_table<'a>(doc: &'a mut toml_edit::Document, name: &str) -> &'a mut dyn toml_edit::TableLike {
    if name.is_empty() { doc.as_table_mut() } else { doc["profiles"][name].as_table_like_mut().expect("validated profile") }
}

fn write_model(table: &mut dyn toml_edit::TableLike, value: Option<&str>) {
    if let Some(id) = value {
        let mut item = toml_edit::Value::from(id);
        if let Some(old) = table.get("model").and_then(|v| v.as_value()) {
            *item.decor_mut() = old.decor().clone();
        }
        table.insert("model", toml_edit::Item::Value(item));
    } else { table.remove("model"); }
}

fn set_model_default_at(home: &Path, id: &str, mark_restart: impl Fn() -> Result<(), AppError>) -> Result<(), AppError> {
    set_model_default_for_install(home, id, || NativeCatalogSource::current(home).picker_ids(), mark_restart)
}

fn set_model_default_for_install(home: &Path, id: &str, native_ids: impl FnOnce() -> Option<Vec<String>>, mark_restart: impl Fn() -> Result<(), AppError>) -> Result<(), AppError> {
    let _files = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _process = model_selection_client::lock_configuration().map_err(|_| engine("Codex 配置正在修改"))?;
    ensure_reset_not_pending(home)?;
    let config = config_path_for(home);
    let text = fs::read_to_string(&config).map_err(|_| engine("Codex 配置无法读取"))?;
    let (cleaned, managed) = cleaned_config_without_external_catalog(&text, &config)?;
    let ids = if managed {
        let catalog: Value = serde_json::from_slice(&read_optional(&catalog_path_for(home))?.unwrap_or_default()).map_err(|_| engine("目录无法解析"))?;
        catalog_model_ids(&catalog)?
    } else {
        native_ids().ok_or_else(|| engine("请先读取本端原生模型目录"))?
    };
    if !ids.iter().any(|s| s == id) { return Err(engine("该模型尚未加入 Codex")); }
    // The END marker is parsed as trivia on the next key. Edit only the user table
    // so changing or adding its first key cannot move it into the catalog block.
    let (mut doc, scope) = preference_scope(&cleaned)?;
    let inherited = doc.get("model").and_then(|v| v.as_str()).map(str::to_owned);
    let table = preference_table(&mut doc, &scope);
    let old = table.get("model").and_then(|v| v.as_str()).map(str::to_owned);
    let mut saved = preferences(home)?;
    if old.as_ref().or(inherited.as_ref()).map(String::as_str) == Some(id) {
        if saved.get(&scope).is_some_and(|r| r.applied == id) { mark_restart()?; }
        return Ok(());
    }
    let previous = saved.get(&scope).and_then(|s| old.as_ref().filter(|id| s.owns(Some(id))).cloned());
    let original = match (&previous, saved.get(&scope)) {
        (Some(_), Some(record)) => record.original.clone(),
        _ => old,
    };
    saved.insert(scope.clone(), ModelPreference { original, applied: id.into(), previous });
    write_model(table, Some(id));
    let save_preference = |values: &Preferences| {
        let receipt = serde_json::to_vec(values).map_err(|_| engine("无法保存默认模型归属"))?;
        atomic_file::write_atomic_preserving_backup(&home.join(DEFAULTS_FILE), &receipt).map_err(|_| engine("无法保存默认模型归属"))
    };
    if read_optional(&config)?.as_deref() != Some(text.as_bytes()) { return Err(engine("配置已更改，请重试")); }
    let next = if managed { merged_config(&doc.to_string(), &catalog_path_for(home))? } else { doc.to_string() };
    save_preference(&saved)?;
    atomic_file::write_atomic_preserving_backup(&config, next.as_bytes()).map_err(|_| engine("无法保存 Codex 默认模型"))?;
    if saved.get_mut(&scope).and_then(|s| s.previous.take()).is_some() { save_preference(&saved)?; }
    mark_restart()
}

fn reset_owned_catalog() -> Result<NativeModelCatalogActionReport, AppError> {
    *PREPARED_NATIVE_CATALOG
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    activation::invalidate_live();
    let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
    let mut result = reset_owned_catalog_at(&home, mark_restart_required)?;
    if usb_guard::current_usb_codex_root().is_some() && ensure_reset_not_pending(&home).is_ok() {
        preflight_usb_catalog()?;
        result.model_ids = catalog_state_for_home(&home)?.model_ids;
    }
    Ok(result)
}

fn reset_owned_catalog_at<M>(
    home: &Path,
    mark_restart: M,
) -> Result<NativeModelCatalogActionReport, AppError>
where
    M: Fn() -> Result<(), AppError>,
{
    reset_owned_catalog_at_with_ops(
        home,
        mark_restart,
        atomic_file::write_atomic_preserving_backup,
        |path| fs::remove_file(path),
    )
}

fn reset_owned_catalog_at_with_ops<M, W, R>(
    home: &Path,
    mark_restart: M,
    write_atomic: W,
    remove_file: R,
) -> Result<NativeModelCatalogActionReport, AppError>
where
    M: Fn() -> Result<(), AppError>,
    W: Fn(&Path, &[u8]) -> std::io::Result<()>,
    R: Fn(&Path) -> std::io::Result<()>,
{
    let _files = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _process_lock = model_selection_client::lock_configuration()
        .map_err(|_| engine("另一个 Codex 配置操作正在进行，请稍后重试恢复默认"))?;
    let config = config_path_for(home);
    let catalog = catalog_path_for(home);
    let sidecar = home.join(SIDECAR_FILE_NAME);
    let config_backup = atomic_file::backup_path(&config);
    let catalog_backup = atomic_file::backup_path(&catalog);
    let sidecar_backup = atomic_file::backup_path(&sidecar);
    let reset_pending = reset_pending_path(home);
    let reset_pending_backup = atomic_file::backup_path(&reset_pending);
    for path in [
        &config,
        &config_backup,
        &catalog,
        &sidecar,
        &catalog_backup,
        &sidecar_backup,
        &reset_pending,
        &reset_pending_backup,
    ] {
        regular_or_absent(path)?;
    }
    let pending_snapshot = read_optional(&reset_pending)?;
    let pending_backup_snapshot = read_optional(&reset_pending_backup)?;
    if pending_backup_snapshot.is_some()
        || pending_snapshot
            .as_deref()
            .is_some_and(|bytes| bytes != RESET_PENDING_CONTENTS)
    {
        return Err(engine(
            "模型目录恢复标记损坏或归属不明；为避免误改文件，无法自动恢复默认",
        ));
    }
    let config_snapshot = read_optional(&config)?;
    let config_text = config_snapshot
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|_| engine("Codex 配置无法安全解析；原配置和模型目录均未改动"))?
        .unwrap_or("");
    let (cleaned_config, managed) = cleaned_config_without_external_catalog(config_text, &config)
        .map_err(|_| {
        engine("检测到外部模型目录配置或配置无法安全解析，已保留原配置；未恢复 Codex 原生目录")
    })?;
    let mut saved = preferences(home)?;
    let (mut doc, scope) = preference_scope(&cleaned_config)?;
    let preference = saved.remove(&scope);
    let table = preference_table(&mut doc, &scope);
    let restore = preference.as_ref().filter(|p| p.owns(table.get("model").and_then(|v| v.as_str())));
    let (cleaned_config, managed) = if let Some(p) = restore {
        write_model(table, p.original.as_deref());
        (doc.to_string(), true)
    } else { (cleaned_config, managed) };
    let config_backup_snapshot = read_optional(&config_backup)?;
    let catalog_snapshot = read_optional(&catalog)?;
    let sidecar_snapshot = read_optional(&sidecar)?;
    let catalog_backup_snapshot = read_optional(&catalog_backup)?;
    let sidecar_backup_snapshot = read_optional(&sidecar_backup)?;
    if read_optional(&config)? != config_snapshot
        || read_optional(&config_backup)? != config_backup_snapshot
        || read_optional(&catalog)? != catalog_snapshot
        || read_optional(&sidecar)? != sidecar_snapshot
        || read_optional(&catalog_backup)? != catalog_backup_snapshot
        || read_optional(&sidecar_backup)? != sidecar_backup_snapshot
    {
        return Err(engine("模型目录或配置已被其他进程修改；本次复位未执行"));
    }
    // Persist recovery intent before mutating either the config or catalog.
    // Add checks this marker and therefore cannot reactivate stale model rows
    // while reset is partially complete.
    if pending_snapshot.is_none() {
        write_atomic(&reset_pending, RESET_PENDING_CONTENTS)
            .map_err(|_| engine("无法建立模型目录恢复标记；本次复位未执行"))?;
        if read_optional(&reset_pending)?.as_deref() != Some(RESET_PENDING_CONTENTS)
            || read_optional(&reset_pending_backup)?.is_some()
        {
            return Err(engine("模型目录恢复标记回读失败；请重试恢复默认"));
        }
    }
    if managed {
        if read_optional(&config)? != config_snapshot {
            return Err(engine("Codex 配置已变化；恢复标记已保留，请重试恢复默认"));
        }
        write_atomic(&config, cleaned_config.as_bytes())
            .map_err(|_| engine("移除管理器配置块失败；模型目录和备份未清理，恢复标记已保留"))?;
    }
    if read_optional(&config)?.as_deref()
        != if managed {
            Some(cleaned_config.as_bytes())
        } else {
            config_snapshot.as_deref()
        }
    {
        return Err(engine(
            "Codex 配置回读不一致；恢复标记已保留，请重试恢复默认",
        ));
    }

    // A malformed/foreign sidecar is only a diagnostics cache and must not
    // prevent clearing the trusted active model catalog. Keep sidecar bytes
    // untouched. Main catalog and backup ownership are evaluated separately.
    let catalog_owned = catalog_snapshot
        .as_deref()
        .is_some_and(|bytes| owned_json_bytes(bytes, CATALOG_IDENTITY));
    let catalog_backup_owned = catalog_backup_snapshot
        .as_deref()
        .is_some_and(|bytes| owned_json_bytes(bytes, CATALOG_IDENTITY));
    if catalog_owned {
        if read_optional(&catalog)?.as_deref() != catalog_snapshot.as_deref() {
            return Err(engine("模型目录已变化；恢复标记已保留，请重试恢复默认"));
        }
        let empty_catalog = serde_json::to_vec_pretty(&empty_native_catalog())
            .map_err(|_| engine("无法生成空模型目录；恢复标记已保留"))?;
        write_atomic(&catalog, &empty_catalog)
            .map_err(|_| engine("清空已验证的模型目录失败；恢复标记已保留，请重试"))?;
        if read_optional(&catalog)?.as_deref() != Some(empty_catalog.as_slice()) {
            return Err(engine("空模型目录回读不一致；恢复标记已保留，请重试"));
        }
    }
    if catalog_backup_owned {
        if read_optional(&catalog_backup)?.as_deref() != catalog_backup_snapshot.as_deref() {
            return Err(engine("模型目录备份已变化；恢复标记已保留，请重试恢复默认"));
        }
        remove_file(&catalog_backup)
            .map_err(|_| engine("清理已验证的旧模型备份失败；恢复标记已保留，请重试"))?;
        if read_optional(&catalog_backup)?.is_some() {
            return Err(engine("旧模型备份仍存在；恢复标记已保留，请重试"));
        }
    }

    let expected_config = if managed {
        Some(cleaned_config.as_bytes())
    } else {
        config_snapshot.as_deref()
    };
    let catalog_is_cleared = if catalog_owned {
        read_optional(&catalog)?
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
            .is_some_and(|value| {
                value.get("identity").and_then(Value::as_str) == Some(CATALOG_IDENTITY)
                    && catalog_model_ids(&value).is_ok_and(|ids| ids.is_empty())
            })
    } else {
        read_optional(&catalog)? == catalog_snapshot
    };
    let backup_is_expected = if catalog_backup_owned {
        read_optional(&catalog_backup)?.is_none()
    } else {
        read_optional(&catalog_backup)? == catalog_backup_snapshot
    };
    if read_optional(&config)?.as_deref() != expected_config
        || read_optional(&config_backup)? != config_backup_snapshot
        || !catalog_is_cleared
        || !backup_is_expected
        || read_optional(&sidecar)? != sidecar_snapshot
        || read_optional(&sidecar_backup)? != sidecar_backup_snapshot
        || read_optional(&reset_pending)?.as_deref() != Some(RESET_PENDING_CONTENTS)
        || read_optional(&reset_pending_backup)?.is_some()
    {
        return Err(engine(
            "恢复期间模型文件或配置再次变化；恢复标记已保留，请重试恢复默认",
        ));
    }

    let unknown_catalog_files = catalog_snapshot
        .as_deref()
        .is_some_and(|bytes| !owned_json_bytes(bytes, CATALOG_IDENTITY))
        || catalog_backup_snapshot
            .as_deref()
            .is_some_and(|bytes| !owned_json_bytes(bytes, CATALOG_IDENTITY));
    let changed = managed;
    // A pending reset is also durable restart intent. On retries the config
    // may already be clean (so `managed` is false), but the previous attempt
    // may have failed to persist the restart marker. Keep retrying that write
    // until it succeeds, and only then clear the reset-pending marker.
    let restart_required = changed || pending_snapshot.is_some();
    let marker_ok = !restart_required || mark_restart().is_ok();
    if unknown_catalog_files {
        return Ok(action_report(
            if restart_required {
                "applied_restart_pending"
            } else {
                "already_native"
            },
            Vec::new(),
            if marker_ok {
                "已恢复 Codex 默认模型。另有归属不明的目录文件已原样保留；恢复流程保持待完成，暂不能添加模型"
            } else {
                "已恢复 Codex 默认模型并保留归属不明的目录文件；重载标记失败，恢复流程仍待完成"
            },
        ));
    }

    if !marker_ok {
        return Ok(action_report(
            "applied_restart_pending",
            Vec::new(),
            "模型目录已恢复，但重载标记写入失败；恢复状态已保留，请再次执行恢复默认",
        ));
    }

    if preference.is_some() {
        let bytes = serde_json::to_vec(&saved).map_err(|_| engine("无法更新默认模型记录"))?;
        write_atomic(&home.join(DEFAULTS_FILE), &bytes).map_err(|_| engine("请重试清理默认模型记录"))?;
    }
    remove_file(&reset_pending)
        .map_err(|_| engine("模型目录已清理，但恢复标记无法移除；请再次执行恢复默认"))?;
    if read_optional(&reset_pending)?.is_some() {
        return Err(engine("恢复标记仍存在；请再次执行恢复默认后再添加模型"));
    }
    Ok(action_report(
        if restart_required {
            "applied_restart_pending"
        } else {
            "already_native"
        },
        Vec::new(),
        if restart_required {
            "已恢复 Codex 原生模型目录；重启 Codex 后生效"
        } else {
            "当前已使用 Codex 原生模型目录"
        },
    ))
}

pub async fn manage_native_model_catalog(
    request: NativeModelCatalogActionRequest,
) -> Result<NativeModelCatalogActionReport, AppError> {
    match request.operation.as_str() {
        "state" => tauri::async_runtime::spawn_blocking(catalog_state).await
            .map_err(|e| AppError::Internal(e.to_string()))?,
        "default" => {
            let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
            let id = request.model_id.as_deref().ok_or_else(|| engine("请选择模型"))?;
            set_model_default_at(&home, id, mark_restart_required)?;
            catalog_state()
        }
        "prepare" => {
            let request_id = request
                .request_id
                .as_deref()
                .ok_or_else(|| engine("模型添加准备请求缺少 requestId"))?;
            let model_id = request
                .model_id
                .as_deref()
                .ok_or_else(|| engine("模型添加准备请求缺少 modelId"))?;
            with_catalog_mutation_lock(&CATALOG_MUTATION_LOCK, async {
                prepare_model_add(request_id, model_id)
            })
            .await
        }
        "add" => {
            let request_id = request
                .request_id
                .as_deref()
                .ok_or_else(|| engine("模型添加请求缺少 requestId"))?;
            let model_id = request
                .model_id
                .as_deref()
                .ok_or_else(|| engine("模型添加请求缺少 modelId"))?;
            let proof_id = request
                .connectivity_proof_id
                .as_deref()
                .ok_or_else(|| engine("模型添加请求缺少测试凭证"))?;
            with_catalog_mutation_lock(
                &CATALOG_MUTATION_LOCK,
                crate::app::gateway_model_probe::add_tested_model(request_id, model_id, proof_id),
            )
            .await
        }
        "reset" => {
            with_catalog_mutation_lock(&CATALOG_MUTATION_LOCK, async {
                crate::app::gateway_model_probe::begin_catalog_reset();
                let result = reset_owned_catalog();
                crate::app::gateway_model_probe::finish_catalog_reset();
                result
            })
            .await
        }
        _ => Err(engine("未知的模型目录操作")),
    }
}

fn merged_config(text: &str, catalog: &Path) -> Result<String, AppError> {
    let without_managed = remove_managed_config(text)?;
    if has_unmanaged_catalog_key(&without_managed) {
        return Err(engine(
            "Codex 已存在未由本管理器管理的 model_catalog_json，已保留原配置",
        ));
    }
    let block = format!(
        "{CONFIG_BEGIN}\nmodel_catalog_json = \"{}\"\n{CONFIG_END}",
        toml_string(catalog)
    );
    let body = without_managed.trim_start_matches('\u{feff}').trim();
    if body.is_empty() {
        return Ok(format!("{block}\n"));
    }
    Ok(format!("{block}\n\n{body}\n"))
}

#[allow(clippy::too_many_arguments)]
fn reattach_detached_catalog<F>(
    config: &Path,
    catalog: &Path,
    cleaned_config: &str,
    config_snapshot: Option<&[u8]>,
    config_backup_snapshot: Option<&[u8]>,
    catalog_snapshot: Option<&[u8]>,
    catalog_backup_snapshot: Option<&[u8]>,
    before_write: F,
) -> Result<(), AppError>
where
    F: FnOnce() -> Result<(), AppError>,
{
    let config_backup = atomic_file::backup_path(config);
    let catalog_backup = atomic_file::backup_path(catalog);
    if read_optional(config)?.as_deref() != config_snapshot
        || read_optional(&config_backup)?.as_deref() != config_backup_snapshot
        || read_optional(catalog)?.as_deref() != catalog_snapshot
        || read_optional(&catalog_backup)?.as_deref() != catalog_backup_snapshot
    {
        return Err(AppError::Busy(
            "配置或模型目录在重新启用前已变化；未覆盖其他修改".into(),
        ));
    }
    let merged = merged_config(cleaned_config, catalog)?;
    before_write()?;
    atomic_file::write_atomic_preserving_backup(config, merged.as_bytes())
        .map_err(|_| engine("重新启用现有模型目录失败；原配置已保留"))
}

struct ActiveRun {
    id: String,
}
impl Drop for ActiveRun {
    fn drop(&mut self) {
        RUNS.lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(&self.id);
    }
}
pub fn cancel(request_id: &str) -> bool {
    if !valid_run_id(request_id) {
        return false;
    }
    // Share the commit boundary: once true is returned, this run cannot write.
    let _files = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    RUNS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .cancel(request_id)
}
pub fn restart_required() -> bool {
    restart_marker_snapshot_checked().ok().flatten().is_some()
}
pub fn restart_required_checked() -> Result<bool, AppError> {
    Ok(restart_marker_snapshot_checked()?.is_some())
}
pub fn restart_marker_snapshot_checked() -> Result<Option<Vec<u8>>, AppError> {
    let _marker = RELOAD_MARKER_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    restart_marker_at(&reload_marker_path()?)
}
pub fn mark_restart_required() -> Result<(), AppError> {
    let _marker = RELOAD_MARKER_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let marker = format!("catalog-updated {}\n", uuid::Uuid::new_v4());
    atomic_file::write_atomic(&reload_marker_path()?, marker.as_bytes())
        .map_err(|_| engine("写入模型目录重载标记失败"))
}
pub fn clear_restart_required() {
    let _marker = RELOAD_MARKER_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Ok(p) = reload_marker_path() {
        let _ = fs::remove_file(p);
    }
}
pub fn clear_restart_marker_if_matches(expected: &[u8]) -> Result<(), AppError> {
    let _marker = RELOAD_MARKER_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let path = reload_marker_path()?;
    clear_restart_marker_at(&path, expected)
}
fn clear_restart_marker_at(path: &Path, expected: &[u8]) -> Result<(), AppError> {
    match restart_marker_at(path)? {
        Some(current) if current == expected => {
            fs::remove_file(path).map_err(|_| engine("清除已应用的模型目录重载标记失败"))?;
            Ok(())
        }
        Some(_) | None => Ok(()),
    }
}
fn regular_or_absent(path: &Path) -> Result<(), AppError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err(engine("模型配置路径包含重解析点"));
                }
            }
            if !meta.file_type().is_file() {
                return Err(engine("模型配置路径不是普通文件"));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(engine("无法读取模型配置路径")),
    }
}
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, AppError> {
    regular_or_absent(path)?;
    let limit = match path.file_name().and_then(|n| n.to_str()) {
        Some(CATALOG_FILE_NAME | "codex-usb-native-model-catalog.json.bak") => CATALOG_LIMIT,
        _ => BODY_LIMIT,
    };
    if fs::metadata(path).is_ok_and(|m| m.len() > limit as u64) {
        return Err(engine("模型配置文件超过大小限制"));
    }
    match fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take((limit + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| engine("无法读取模型配置文件"))?;
            if bytes.len() > limit {
                return Err(engine("模型配置文件超过大小限制"));
            }
            Ok(Some(bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(engine("无法读取模型配置文件")),
    }
}
fn remove_managed_config(text: &str) -> Result<String, AppError> {
    let mut output = String::new();
    let mut managed = false;
    let mut seen = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == CONFIG_BEGIN {
            if managed || seen {
                return Err(engine("模型目录托管块重复，保留原配置"));
            }
            managed = true;
            seen = true;
            continue;
        }
        if trimmed == CONFIG_END {
            if !managed {
                return Err(engine("模型目录托管块损坏，保留原配置"));
            }
            managed = false;
            continue;
        }
        if managed {
            // Never delete a user setting that was inserted inside our block.
            if !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && !trimmed
                    .strip_prefix("model_catalog_json")
                    .is_some_and(|s| s.trim_start().starts_with('='))
            {
                return Err(engine("模型目录托管块含用户配置，保留原配置"));
            }
        } else {
            output.push_str(line);
        }
    }
    if managed {
        return Err(engine("模型目录托管块未闭合，保留原配置"));
    }
    Ok(output)
}
fn toml_string(value: &Path) -> String {
    value
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn deactivate_owned_catalog(config: &Path) -> Result<bool, AppError> {
    let Some(bytes) = read_optional(config)? else {
        return Ok(false);
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| engine("Codex 配置不是 UTF-8，未修改"))?;
    let cleaned = remove_managed_config(text)?;
    if cleaned.as_bytes() == bytes {
        return Ok(false);
    }
    // A user-edited managed block may point to an unrelated catalog. Refuse
    // to detach it merely because its surrounding comment looks familiar.
    let expected_path = config
        .parent()
        .ok_or_else(|| engine("模型配置没有父目录"))?
        .join(CATALOG_FILE_NAME);
    let expected = format!("model_catalog_json = \"{}\"", toml_string(&expected_path));
    let mut managed = false;
    let mut matched = 0;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == CONFIG_BEGIN {
            managed = true;
            continue;
        }
        if trimmed == CONFIG_END {
            managed = false;
            continue;
        }
        if managed && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if trimmed != expected {
                return Err(engine("模型目录引用已由用户修改，未自动移除"));
            }
            matched += 1;
        }
    }
    if matched != 1 {
        return Err(engine("模型目录引用不明确，未自动移除"));
    }
    if expected_path.exists() && !owned_json(&expected_path, CATALOG_IDENTITY) {
        return Err(engine("模型目录文件不是本管理器所有，未自动移除引用"));
    }
    regular_or_absent(&atomic_file::backup_path(config))?;
    if read_optional(config)?.as_deref() != Some(bytes.as_slice()) {
        return Err(engine("Codex 配置已被其他进程修改，请重试"));
    }
    atomic_file::write_atomic_preserving_backup(config, cleaned.as_bytes())
        .map_err(|_| engine("停用旧模型目录失败"))?;
    mark_restart_required()?;
    Ok(true)
}
fn owned_json(path: &Path, identity: &str) -> bool {
    read_optional(path)
        .ok()
        .flatten()
        .is_some_and(|bytes| owned_json_bytes(&bytes, identity))
}
fn owned_json_bytes(bytes: &[u8], identity: &str) -> bool {
    serde_json::from_slice::<Value>(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes))
        .ok()
        .is_some_and(|value| value.get("identity").and_then(Value::as_str) == Some(identity))
}
pub fn cleanup() -> Result<bool, AppError> {
    activation::invalidate_live();
    let _files = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .active
        .as_ref()
    {
        active.cancelled.store(true, AtomicOrdering::Release);
    }
    let config = config_path()?;
    let mut changed = deactivate_owned_catalog(&config)?;
    let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
    for (name, identity) in [
        (CATALOG_FILE_NAME, CATALOG_IDENTITY),
        (SIDECAR_FILE_NAME, SIDECAR_IDENTITY),
    ] {
        let path = home.join(name);
        for p in [&path, &atomic_file::backup_path(&path)] {
            if owned_json(p, identity) {
                fs::remove_file(p).map_err(|_| engine("删除托管模型文件失败"))?;
                changed = true;
            }
        }
    }
    clear_restart_required();
    Ok(changed)
}
pub(crate) fn provider_base(provider_id: &str) -> Result<String, AppError> {
    let value: Value =
        serde_json::from_str(include_str!("../../resources/ccswitch/providers.json"))
            .map_err(|_| engine("内置 provider 资源无效"))?;
    let provider = value
        .get("providers")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|v| v.get("id").and_then(Value::as_str) == Some(provider_id))
        })
        .ok_or_else(|| engine("当前绑定没有本地 Responses provider"))?;
    if provider.get("protocol").and_then(Value::as_str) != Some("responses") {
        return Err(engine("当前 provider 不是 Responses 协议"));
    }
    let raw = provider
        .get("baseUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| engine("provider 缺少地址"))?;
    let mut url = url::Url::parse(raw).map_err(|_| engine("provider 地址无效"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
    {
        return Err(engine("provider 地址不安全"));
    }
    let path = format!("{}/", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url.to_string())
}
fn binding_context(
    binding: &codex_usb_license::UsbAccountBinding,
    base: &str,
    version: Option<String>,
) -> CapabilityContext {
    // Only public binding identifiers, never the credential or account password.
    let identity = serde_json::to_vec(&(
        binding.ccswitch.provider_id.as_str(),
        base,
        binding.account_ref.as_str(),
        binding.ccswitch.credential_id.as_str(),
        binding.ccswitch.group_id,
        binding.sub2api_user_id,
    ))
    .unwrap_or_default();
    CapabilityContext {
        binding_fingerprint: digest_hex(&identity),
        codex_version: version,
        native_runtime_version: None,
        adapter_version: None,
    }
}
fn read_sidecar(
    path: &Path,
    context: &CapabilityContext,
) -> Result<Option<CapabilitySidecar>, AppError> {
    let Some(bytes) = read_optional(path)? else {
        return Ok(None);
    };
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| engine("能力 sidecar 损坏，保留原文件"))?;
    if value.get("identity").and_then(Value::as_str) != Some(SIDECAR_IDENTITY) {
        return Err(engine("能力 sidecar 非本管理器所有，未覆盖"));
    }
    // The scheduler checkpoint is parsed separately from cached diagnostics.
    // A checkpoint can never affect model authority or cache eligibility.
    let mut cache_value = value;
    if let Some(object) = cache_value.as_object_mut() {
        object.remove("autoSetup");
    }
    let mut sidecar: CapabilitySidecar = serde_json::from_value(cache_value)
        .map_err(|_| engine("能力 sidecar schema 不支持，未覆盖"))?;
    if !matches!(sidecar.schema_version, 1..=3) || sidecar.models.len() > 512 {
        return Err(engine("能力 sidecar schema 不支持，未覆盖"));
    }
    // Persisted runtime information is display/scheduling data, not proof.
    let mut observed_context = sidecar.context.clone();
    observed_context.native_runtime_version = None;
    let mut expected_context = context.clone();
    expected_context.native_runtime_version = None;
    if observed_context != expected_context {
        return Ok(None);
    }
    sidecar.models.retain(|m| {
        safe_identifier(&m.model_id) && m.owned_by.as_deref().is_none_or(safe_identifier)
    });
    for model in &mut sidecar.models {
        model.discard_cached_authority();
        // Do not reflect arbitrary error strings from disk into the UI/log.
        model.error_code = None;
        if model.checked_at.is_some_and(|at| at > unix_seconds()) {
            model.checked_at = None;
        }
    }
    Ok(Some(sidecar))
}
fn finalize_report(
    report: &mut NativeModelCatalogReport,
    context: &CapabilityContext,
    native: &[crate::app::model_capability::NativeRuntimeEvidence],
) {
    for model in &mut report.models {
        let proof = native
            .iter()
            .find(|p| p.model_id == model.model_id && p.owned_by == model.owned_by);
        model.evaluate(context, proof, unix_seconds());
    }
    report.model_count = report.models.len();
    report.ready_count = report
        .models
        .iter()
        .filter(|m| m.state == ModelState::Ready)
        .count();
    report.quarantined_count = report
        .models
        .iter()
        .filter(|m| m.state == ModelState::Quarantined)
        .count();
    // Eligibility and application are different outcomes. publish sets this
    // only after the existing configuration writer acknowledges the change.
    report.default_model = None;
}

#[cfg(test)]
fn activation_failure_status(report: &NativeModelCatalogReport) -> &'static str {
    if report.default_model.is_some() {
        "applied_restart_pending"
    } else if report.activation_status == "outcome_unconfirmed" {
        "outcome_unconfirmed"
    } else {
        "incomplete"
    }
}

fn mark_new_auto_operation_required(report: &mut NativeModelCatalogReport) {
    report.status = "failed".into();
    report.native_status = "incomplete".into();
    report.activation_status = "not_eligible".into();
    report.error_kind = Some("auto-setup-new-operation-required".into());
    report.message =
        "上次自动配置无法在原启动周期和截止时间内安全续跑；需重新确认费用并显式开始新操作".into();
}

/// Legacy internal entrypoint; interactive callers use a cancellable run ID.
pub async fn refresh(force: bool) -> Result<NativeModelCatalogReport, AppError> {
    refresh_requested(force, None, std::future::ready(None), None).await
}
pub async fn refresh_requested<F>(
    force: bool,
    request_id: Option<String>,
    runtime_target: F,
    native_verification: Option<NativeVerificationOptions>,
) -> Result<NativeModelCatalogReport, AppError>
where
    F: std::future::Future<Output = Option<NativeRuntimeTarget>>,
{
    if native_verification.is_some() {
        return Err(engine("legacy-auto-activation-disabled"));
    }
    let native_requested = false;
    let id = request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if !valid_run_id(&id) {
        return Err(engine("无效的模型探测请求 ID"));
    }
    let Ok(_run) = REFRESH_LOCK.try_lock() else {
        return Ok(report(&id, "busy", "上一次模型探测仍在收尾，请稍后重试"));
    };
    let cancelled = match RUNS.lock().unwrap_or_else(|e| e.into_inner()).begin(&id) {
        Ok(flag) => flag,
        Err(RunAdmission::Busy) => {
            return Ok(report(&id, "busy", "探测请求仍在收尾，或取消登记已达上限"));
        }
        Err(RunAdmission::Cancelled) => {
            return Ok(report(&id, "cancelled", "探测在开始前已取消；未修改目录"));
        }
        Err(RunAdmission::Finished) => {
            return Ok(report(
                &id,
                "cancelled",
                "该请求已结束；重试须使用新请求 ID",
            ));
        }
    };
    let _active = ActiveRun { id: id.clone() };
    let home = codex_home_dir().ok_or_else(|| engine("无法确定 Codex 用户目录"))?;
    let config = config_path()?;
    {
        let _files = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if cancelled.load(AtomicOrdering::Acquire) {
            return Ok(report(&id, "cancelled", "探测已取消；未修改目录"));
        }
        if !activation::current_catalog_is_verified(&home) {
            activation::invalidate_live();
            deactivate_owned_catalog(&config)?;
        }
    }
    // Authorization and identity checks precede every cache fast path.
    let Some(binding) = usb_guard::authorized_account_binding()? else {
        return Ok(report(
            &id,
            "skipped",
            "未取得有效 U 盘绑定；未复用旧模型能力",
        ));
    };
    let api_key = binding.ccswitch.device_api_key.trim();
    if api_key.is_empty() {
        return Ok(report(&id, "skipped", "绑定缺少设备凭据；模型未验证"));
    }
    let base = match provider_base(&binding.ccswitch.provider_id) {
        Ok(base) => base,
        Err(_) => {
            return Ok(report(
                &id,
                "skipped",
                "当前 provider 未配置本地 Responses 探测",
            ));
        }
    };
    let target = runtime_target.await;
    let version = target
        .as_ref()
        .map(|t| t.desktop_version.clone())
        .filter(|v| safe_identifier(v));
    if cancelled.load(AtomicOrdering::Acquire) {
        return Ok(report(&id, "cancelled", "探测已取消；未读取旧能力缓存"));
    }
    let mut context = binding_context(&binding, &base, version);
    let sidecar_path = home.join(SIDECAR_FILE_NAME);
    let mut expected_sidecar_bytes = read_optional(&sidecar_path)?;
    let cached = read_sidecar(&sidecar_path, &context)?;
    let mut result = report(&id, "discovered", "模型发现不等于 Code Agent 已验证");
    result.sidecar_path = Some(sidecar_path.to_string_lossy().into_owned());
    if native_requested {
        result.native_status = "pending".into();
        result.activation_status = "pending".into();
    }
    if let Some(sidecar) = cached.as_ref() {
        result.models = sidecar.models.clone();
        // Even a same-binding cached model ID must not echo the active secret.
        result.models.retain(|m| {
            !m.model_id.contains(api_key)
                && m.owned_by.as_ref().is_none_or(|v| !v.contains(api_key))
        });
        result.fetched_at = Some(format!("unix:{}", sidecar.fetched_at));
        if !force
            && !native_requested
            && !result.models.is_empty()
            && sidecar.fetched_at <= unix_seconds()
            && unix_seconds() - sidecar.fetched_at <= EVIDENCE_TTL_SECONDS
        {
            finalize_report(&mut result, &context, &[]);
            result.message =
                "使用同绑定的发现缓存；未验证原生 Shell、Skills 或 Code Agent 兼容性".into();
            return Ok(result);
        }
    }
    let start_new_auto_operation = native_verification
        .as_ref()
        .is_some_and(|options| options.start_new_operation);
    let persisted_auto_setup = match read_auto_setup_checkpoint(expected_sidecar_bytes.as_deref()) {
        Ok(checkpoint) => checkpoint,
        Err(_) if native_requested && start_new_auto_operation => None,
        Err(_) if native_requested => {
            mark_new_auto_operation_required(&mut result);
            return Ok(result);
        }
        Err(error) => return Err(error),
    };
    let setup_start_clock = if native_requested {
        match read_setup_clock() {
            Some(clock) => Some(clock),
            None => {
                result.status = "failed".into();
                result.native_status = "incomplete".into();
                result.activation_status = "not_eligible".into();
                result.error_kind = Some("auto-setup-clock-unavailable".into());
                result.message = "无法读取 Windows 单调时钟和启动标识；未发送模型生成请求".into();
                return Ok(result);
            }
        }
    } else {
        None
    };
    let started = Instant::now();
    let mut deadline = started
        + if native_requested {
            activation::AUTO_SETUP_BUDGET
        } else {
            REFRESH_BUDGET
        };
    if native_requested && !start_new_auto_operation {
        if let Some(checkpoint) = persisted_auto_setup.as_ref() {
            let clock = setup_start_clock
                .as_ref()
                .expect("auto setup clock was read");
            let now_ms = windows_tick_now().unwrap_or(clock.monotonic_ms);
            if !valid_auto_setup_checkpoint_shape(checkpoint)
                || checkpoint.boot_identity != clock.boot_identity
                || checkpoint.phase == AutoSetupPhase::ApplyPending
                || matches!(checkpoint.phase, AutoSetupPhase::Complete)
                || now_ms >= checkpoint.deadline_monotonic_ms
            {
                mark_new_auto_operation_required(&mut result);
                return Ok(result);
            }
            let remaining = checkpoint.deadline_monotonic_ms - now_ms;
            if remaining <= activation::AUTO_SETUP_APPLY_RESERVE.as_millis() as u64 {
                mark_new_auto_operation_required(&mut result);
                return Ok(result);
            }
            deadline = Instant::now() + Duration::from_millis(remaining);
        }
    }
    let discovery_deadline = if native_requested {
        deadline - activation::AUTO_SETUP_APPLY_RESERVE
    } else {
        started + REFRESH_BUDGET
    };
    let client = ProbeClient::new(&base, api_key, cancelled.clone(), discovery_deadline)
        .map_err(|_| engine("无法初始化模型探测客户端"))?
        .with_run_id(&id);
    let mut discovered = None;
    let mut discovery_error = ProbeError::Network;
    for attempt in 1..=3_u32 {
        result.attempts = attempt;
        let fetched = match client.health().await {
            Ok(()) => client.models().await,
            Err(e) => Err(e),
        };
        match fetched {
            Ok(value) => {
                discovered = Some(value);
                break;
            }
            Err(e) => {
                discovery_error = e;
                if !e.retryable()
                    || matches!(
                        e,
                        ProbeError::Cancelled
                            | ProbeError::Unauthorized
                            | ProbeError::BudgetExhausted
                    )
                {
                    break;
                }
            }
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
        }
    }
    let Some(payload) = discovered else {
        result.status = if discovery_error == ProbeError::Cancelled {
            "cancelled"
        } else if result.models.is_empty() {
            "failed"
        } else {
            "stale"
        }
        .into();
        result.gateway_status = if discovery_error == ProbeError::Unauthorized {
            "unauthorized"
        } else {
            "unavailable"
        }
        .into();
        result.error_kind = Some(discovery_error.code().into());
        result.message = "网关探测未完成；旧发现信息仅供诊断，可手动重试，安装状态不受影响".into();
        finalize_report(&mut result, &context, &[]);
        return Ok(result);
    };
    let source = payload
        .get("data")
        .or_else(|| payload.get("models"))
        .and_then(Value::as_array);
    if source.is_none_or(|items| items.len() > 512) {
        return Ok(report(&id, "failed", "网关模型列表格式无效或超过数量限制"));
    }
    let certified_model_ids = if native_requested {
        let compatibility_payload = match client.codex_compatibility().await {
            Ok(value) => value,
            Err(error) => {
                result.status = "failed".into();
                result.gateway_status = if error == ProbeError::Unauthorized {
                    "unauthorized"
                } else {
                    "unavailable"
                }
                .into();
                result.activation_status = "not_eligible".into();
                result.error_kind = Some(error.code().into());
                result.message = "服务端认证目录不可用或未通过校验；未发送模型生成请求".into();
                finalize_report(&mut result, &context, &[]);
                return Ok(result);
            }
        };
        let manifest =
            match validate_compatibility_manifest(&compatibility_payload, &payload, api_key) {
                Ok(value) => value,
                Err(code) => {
                    result.status = "failed".into();
                    result.activation_status = "not_eligible".into();
                    result.error_kind = Some(code.into());
                    result.message =
                        "服务端认证目录与当前模型目录不一致；未发送模型生成请求".into();
                    finalize_report(&mut result, &context, &[]);
                    return Ok(result);
                }
            };
        let certified_ids = manifest.model_priority.clone();
        let binding_data = serde_json::to_vec(&(
            manifest.service_revision.as_str(),
            manifest.profile_id.as_str(),
            manifest.model_priority.as_slice(),
            manifest
                .models
                .iter()
                .map(|model| model.certification_id.as_str())
                .collect::<Vec<_>>(),
        ))
        .unwrap_or_default();
        context.adapter_version = Some(format!(
            "codex-compatibility:{}:{}",
            manifest.service_revision,
            digest_hex(&binding_data),
        ));
        result.service_revision = Some(manifest.service_revision);
        certified_ids
    } else {
        Vec::new()
    };
    let normalized = normalize_models(parse_gateway_models(&payload));
    result.models = normalized
        .into_iter()
        .filter(|m| {
            !m.raw_id.contains(api_key) && m.owned_by.as_ref().is_none_or(|v| !v.contains(api_key))
        })
        .map(|m| {
            let mut model = ModelCapabilityReport::discovered(m.raw_id, m.owned_by);
            if let Some(old) = cached.as_ref().and_then(|cache| {
                cache
                    .models
                    .iter()
                    .find(|old| old.model_id == model.model_id && old.owned_by == model.owned_by)
            }) {
                model.checked_at = old.checked_at;
            }
            model
        })
        .collect();
    if native_requested {
        result
            .models
            .retain(|model| certified_model_ids.iter().any(|id| id == &model.model_id));
        result.models.sort_by_key(|model| {
            certified_model_ids
                .iter()
                .position(|id| id == &model.model_id)
                .unwrap_or(3)
        });
        if result.models.iter().any(|model| {
            result
                .models
                .iter()
                .filter(|candidate| candidate.model_id == model.model_id)
                .count()
                != 1
        }) || certified_model_ids
            .iter()
            .any(|id| !result.models.iter().any(|model| &model.model_id == id))
        {
            result.status = "failed".into();
            result.activation_status = "not_eligible".into();
            result.error_kind = Some("certified-model-catalog-mismatch".into());
            result.message =
                "认证模型目录未与当前 group 模型 ID 唯一匹配；未发送模型生成请求".into();
            finalize_report(&mut result, &context, &[]);
            return Ok(result);
        }
    } else {
        // Retry older or previously unvisited entries first; a large catalog
        // cannot starve later models by restarting at index zero every time.
        result.models.sort_by(|a, b| {
            a.checked_at
                .cmp(&b.checked_at)
                .then_with(|| a.model_id.cmp(&b.model_id))
        });
    }
    let mut auto_checkpoint = persisted_auto_setup.clone();
    if native_requested {
        let start_clock = setup_start_clock
            .as_ref()
            .expect("auto setup clock was read");
        let now_clock = read_setup_clock()
            .ok_or_else(|| engine("无法复核 Windows 单调时钟和启动标识；未发送模型生成请求"))?;
        let service_revision = result
            .service_revision
            .as_deref()
            .ok_or_else(|| engine("认证目录缺少服务 revision；未发送模型生成请求"))?;
        let scope_material = serde_json::to_vec(&(
            context.binding_fingerprint.as_str(),
            context.adapter_version.as_deref(),
            service_revision,
            certified_model_ids.as_slice(),
        ))
        .unwrap_or_default();
        let authorization_scope_sha256 = digest_hex(&scope_material);
        let mut checkpoint = if start_new_auto_operation || persisted_auto_setup.is_none() {
            new_auto_setup_checkpoint(
                &id,
                &certified_model_ids,
                service_revision,
                &authorization_scope_sha256,
                start_clock,
            )?
        } else {
            let mut previous = persisted_auto_setup
                .clone()
                .expect("checkpoint was checked");
            let can_resume = auto_setup_checkpoint_matches_resume(
                &previous,
                &now_clock,
                service_revision,
                &authorization_scope_sha256,
                &certified_model_ids,
            );
            if !can_resume {
                mark_new_auto_operation_required(&mut result);
                return Ok(result);
            }
            mark_prior_candidate_results_untrusted(&mut previous);
            let remaining_ms = previous.deadline_monotonic_ms - now_clock.monotonic_ms;
            if !has_untouched_auto_candidates(&previous)
                || remaining_ms <= activation::AUTO_SETUP_APPLY_RESERVE.as_millis() as u64
            {
                mark_new_auto_operation_required(&mut result);
                return Ok(result);
            }
            deadline = Instant::now() + Duration::from_millis(remaining_ms);
            previous
        };
        checkpoint.phase = AutoSetupPhase::GatewayVerification;
        persist_auto_setup_checkpoint(
            &sidecar_path,
            &mut expected_sidecar_bytes,
            &context,
            &result.models,
            &checkpoint,
            &binding,
            &home,
        )?;
        auto_checkpoint = Some(checkpoint);
    }
    result.gateway_status = "connected".into();
    let mut raw_id_counts = BTreeMap::new();
    for model in &result.models {
        *raw_id_counts
            .entry(model.model_id.clone())
            .or_insert(0usize) += 1;
    }
    let mut candidate_deadlines = BTreeMap::new();
    for index in 0..result.models.len() {
        let model_id = result.models[index].model_id.clone();
        if raw_id_counts.get(&model_id).copied().unwrap_or_default() != 1 {
            result.models[index].error_code = Some("ambiguous-model-owner".into());
            continue;
        }
        // Ordinary refresh is metadata-only. One-click setup probes only the
        // exact candidates independently certified by the server manifest.
        if !should_probe_gateway_model(native_requested, &certified_model_ids, &model_id) {
            continue;
        }
        if native_requested
            && auto_checkpoint.as_ref().is_some_and(|checkpoint| {
                checkpoint.candidates.iter().any(|candidate| {
                    candidate.model_id == model_id
                        && candidate.status != AutoSetupCandidateStatus::Untouched
                })
            })
        {
            continue;
        }
        if cancelled.load(AtomicOrdering::Acquire) {
            break;
        }
        let candidate_started = Instant::now();
        let candidate_deadline = (candidate_started + activation::NATIVE_REFRESH_BUDGET)
            .min(deadline - activation::AUTO_SETUP_APPLY_RESERVE);
        candidate_deadlines.insert(model_id.clone(), candidate_deadline);
        if let Some(checkpoint) = auto_checkpoint.as_mut() {
            if let Some(candidate) = checkpoint
                .candidates
                .iter_mut()
                .find(|candidate| candidate.model_id == model_id)
            {
                candidate.status = AutoSetupCandidateStatus::Inflight;
                candidate.result_code = Some("probe-inflight".into());
            }
            persist_auto_setup_checkpoint(
                &sidecar_path,
                &mut expected_sidecar_bytes,
                &context,
                &result.models,
                checkpoint,
                &binding,
                &home,
            )?;
        }
        if Instant::now() >= candidate_deadline {
            result.models[index].error_code = Some(ProbeError::BudgetExhausted.code().into());
            if let Some(checkpoint) = auto_checkpoint.as_mut() {
                if let Some(candidate) = checkpoint
                    .candidates
                    .iter_mut()
                    .find(|candidate| candidate.model_id == model_id)
                {
                    candidate.status = AutoSetupCandidateStatus::Failed;
                    candidate.result_code = Some("deadline-exhausted".into());
                }
                persist_auto_setup_checkpoint(
                    &sidecar_path,
                    &mut expected_sidecar_bytes,
                    &context,
                    &result.models,
                    checkpoint,
                    &binding,
                    &home,
                )?;
            }
            continue;
        }
        let candidate_client =
            match ProbeClient::new(&base, api_key, cancelled.clone(), candidate_deadline) {
                Ok(client) => client.with_run_id(&id),
                Err(error) => {
                    result.models[index].error_code = Some(error.code().into());
                    if let Some(checkpoint) = auto_checkpoint.as_mut() {
                        if let Some(candidate) = checkpoint
                            .candidates
                            .iter_mut()
                            .find(|candidate| candidate.model_id == model_id)
                        {
                            candidate.status = if error == ProbeError::Cancelled {
                                AutoSetupCandidateStatus::Uncertain
                            } else {
                                AutoSetupCandidateStatus::Failed
                            };
                            candidate.result_code = Some(
                                if error == ProbeError::Cancelled {
                                    "cancelled"
                                } else {
                                    "gateway-incomplete"
                                }
                                .into(),
                            );
                        }
                        persist_auto_setup_checkpoint(
                            &sidecar_path,
                            &mut expected_sidecar_bytes,
                            &context,
                            &result.models,
                            checkpoint,
                            &binding,
                            &home,
                        )?;
                    }
                    if error == ProbeError::Cancelled {
                        break;
                    }
                    continue;
                }
            };
        if let Err(error) = candidate_client.check() {
            result.models[index].error_code = Some(error.code().into());
            if let Some(checkpoint) = auto_checkpoint.as_mut() {
                if let Some(candidate) = checkpoint
                    .candidates
                    .iter_mut()
                    .find(|candidate| candidate.model_id == model_id)
                {
                    candidate.status = if error == ProbeError::Cancelled {
                        AutoSetupCandidateStatus::Uncertain
                    } else {
                        AutoSetupCandidateStatus::Failed
                    };
                    candidate.result_code = Some(
                        if error == ProbeError::Cancelled {
                            "cancelled"
                        } else {
                            "gateway-incomplete"
                        }
                        .into(),
                    );
                }
                persist_auto_setup_checkpoint(
                    &sidecar_path,
                    &mut expected_sidecar_bytes,
                    &context,
                    &result.models,
                    checkpoint,
                    &binding,
                    &home,
                )?;
            }
            if error == ProbeError::Cancelled {
                break;
            }
            continue;
        }
        candidate_client
            .probe_model(&mut result.models[index], unix_seconds())
            .await;
        let complete = gateway_matrix_complete(&result.models[index]);
        if let Some(checkpoint) = auto_checkpoint.as_mut() {
            if let Some(candidate) = checkpoint
                .candidates
                .iter_mut()
                .find(|candidate| candidate.model_id == model_id)
            {
                candidate.status = if complete {
                    AutoSetupCandidateStatus::GatewayComplete
                } else {
                    AutoSetupCandidateStatus::Failed
                };
                candidate.result_code = Some(
                    if complete {
                        "gateway-complete"
                    } else {
                        "gateway-incomplete"
                    }
                    .into(),
                );
            }
            persist_auto_setup_checkpoint(
                &sidecar_path,
                &mut expected_sidecar_bytes,
                &context,
                &result.models,
                checkpoint,
                &binding,
                &home,
            )?;
        }
        if cancelled.load(AtomicOrdering::Acquire) {
            break;
        }
    }
    drop(client);
    if let Some(checkpoint) = auto_checkpoint.as_mut() {
        checkpoint.phase = AutoSetupPhase::NativeVerification;
        persist_auto_setup_checkpoint(
            &sidecar_path,
            &mut expected_sidecar_bytes,
            &context,
            &result.models,
            checkpoint,
            &binding,
            &home,
        )?;
    }
    let native = if native_requested {
        activation::collect(
            &mut result.models,
            &context,
            target.as_ref(),
            &binding,
            &base,
            &home,
            &id,
            &candidate_deadlines,
            cancelled.clone(),
            deadline,
        )
        .await
    } else {
        activation::NativeBatch::empty()
    };
    if let Some(first) = native.results.first() {
        context.native_runtime_version = Some(first.runtime_version.clone());
    }
    let proofs = native.proofs();
    finalize_report(&mut result, &context, &proofs);
    if native_requested {
        result.native_status = if result.ready_count > 0 {
            "verified"
        } else {
            "incomplete"
        }
        .into();
        if let Some(checkpoint) = auto_checkpoint.as_mut() {
            for candidate in &mut checkpoint.candidates {
                if candidate.status != AutoSetupCandidateStatus::GatewayComplete {
                    continue;
                }
                let ready = result.models.iter().any(|model| {
                    model.model_id == candidate.model_id && model.state == ModelState::Ready
                });
                candidate.status = if ready {
                    AutoSetupCandidateStatus::NativeComplete
                } else {
                    AutoSetupCandidateStatus::Failed
                };
                candidate.result_code = Some(
                    if ready {
                        "native-complete"
                    } else {
                        "native-incomplete"
                    }
                    .into(),
                );
            }
            let is_cancelled = cancelled.load(AtomicOrdering::Acquire);
            checkpoint.phase = if result.ready_count > 0 && !is_cancelled {
                AutoSetupPhase::ApplyPending
            } else {
                AutoSetupPhase::Incomplete
            };
            persist_auto_setup_checkpoint(
                &sidecar_path,
                &mut expected_sidecar_bytes,
                &context,
                &result.models,
                checkpoint,
                &binding,
                &home,
            )?;
        }
    }
    if cancelled.load(AtomicOrdering::Acquire) {
        result.status = "cancelled".into();
        result.error_kind = Some("probe-cancelled".into());
        result.message = "探测已取消；未写入迟到结果".into();
        return Ok(result);
    }
    // All final writes run on one blocking worker. Cancellation waits for the
    // same commit boundary and cannot claim to undo an acknowledged commit.
    let mut auto_setup_state = if native_requested {
        auto_checkpoint
    } else {
        persisted_auto_setup
    };
    tauri::async_runtime::spawn_blocking(move || {
        let _files = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = (|| -> Result<NativeModelCatalogReport, AppError> {
            let current = usb_guard::authorized_account_binding()?;
            if current.as_ref() != Some(&binding)
                || codex_home_dir().as_ref() != Some(&home)
                || cancelled.load(AtomicOrdering::Acquire) {
                return Ok(report(&id, "cancelled", "授权或用户目录已变化；未写入旧请求结果"));
            }
            if read_optional(&sidecar_path)? != expected_sidecar_bytes {
                return Err(engine("能力文件已被其他进程修改，本次结果未覆盖；请重试"));
            }
            let backup = atomic_file::backup_path(&sidecar_path);
            regular_or_absent(&backup)?;
            if backup.exists() && !owned_json(&backup, SIDECAR_IDENTITY) {
                return Err(engine("能力备份不归本管理器所有，未覆盖"));
            }
            let observed = unix_seconds();
            let sidecar = CapabilitySidecar {
                schema_version: if auto_setup_state.is_some() { 3 } else { 2 },
                identity: SIDECAR_IDENTITY.into(),
                context: context.clone(),
                fetched_at: observed,
                models: result.models.clone(),
                auto_setup: auto_setup_state.clone(),
            };
            let bytes = serde_json::to_vec_pretty(&sidecar).map_err(|_| engine("能力结果序列化失败"))?;
            if bytes.len() > BODY_LIMIT { return Err(engine("能力结果超过本地大小限制")); }
            atomic_file::write_atomic(&sidecar_path, &bytes).map_err(|_| engine("能力结果写入失败，可重试"))?;
            expected_sidecar_bytes = Some(bytes);
            result.fetched_at = Some(format!("unix:{observed}"));
            result.status = if result.models.iter().any(|m| m.error_code.is_some()) { "partial" } else { "discovered" }.into();
            if native_requested {
                result.activation_status = "not_eligible".into();
                result.error_kind = Some(native.error.unwrap_or("native-verification-incomplete").into());
            } else {
                result.error_kind = Some("native_verification_not_requested".into());
            }
            complete_auto_setup_after_apply(
                result.activation_status == "applied",
                auto_setup_state.as_mut(),
                result.default_model.as_deref(),
                &context,
                observed,
                &result.models,
                &mut expected_sidecar_bytes,
                || read_optional(&sidecar_path),
                |bytes| atomic_file::write_atomic(&sidecar_path, bytes)
                    .map_err(|_| engine("最终检查点原子写入失败")),
                || activation::confirm_setup_complete(&home),
            )?;
            result.message = if native_requested {
                format!("已对服务端认证候选执行原生验证；本次目录发现 {} 个，原生验证通过 {} 个，测试未通过 {} 个；应用状态：{}。",
                    result.model_count, result.ready_count, result.quarantined_count, result.activation_status)
            } else {
                format!("网关已连接，发现 {} 个模型；尚未进行 Codex 原生验证。", result.model_count)
            };
            Ok(result)
        })();
        RUNS.lock().unwrap_or_else(|e| e.into_inner()).finish(&id);
        outcome
    }).await.map_err(|_| engine("模型结果提交任务未完成"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reload_marker_check_only_treats_a_confirmed_missing_file_as_clear() {
        let root = std::env::temp_dir().join(format!(
            "codex-model-reload-marker-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();
        let marker = root.join(RELOAD_MARKER_FILE_NAME);

        assert!(restart_marker_at(&marker).unwrap().is_none());
        fs::write(&marker, b"catalog-updated generation-1\n").unwrap();
        let first_generation = restart_marker_at(&marker).unwrap().unwrap();
        fs::write(&marker, b"catalog-updated generation-2\n").unwrap();
        let second_generation = restart_marker_at(&marker).unwrap().unwrap();
        clear_restart_marker_at(&marker, &first_generation).unwrap();
        assert_eq!(
            restart_marker_at(&marker).unwrap(),
            Some(second_generation.clone())
        );
        clear_restart_marker_at(&marker, &second_generation).unwrap();
        assert!(restart_marker_at(&marker).unwrap().is_none());
        fs::create_dir(&marker).unwrap();
        assert!(restart_marker_at(&marker).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tested_catalog_entry_preserves_exact_id_and_inherits_native_input_modalities() {
        let entry = conservative_tested_model_entry("vendor/model-latest", Some("vendor"), 3);
        assert_eq!(entry["slug"], "vendor/model-latest");
        assert!(entry.get("input_modalities").is_none());
        assert_eq!(entry["description"], "Gateway model supplied by the configured provider; text response verified, image understanding not separately tested.");
        assert_eq!(entry["base_instructions"], MODEL_BASE_INSTRUCTIONS);
        assert!(!MODEL_BASE_INSTRUCTIONS.contains("prefer local sequential work"));
        assert_eq!(entry["supports_search_tool"], false);
        assert!(entry.get("node_repl_disabled").is_none());
        assert_eq!(entry["supported_reasoning_levels"], json!([]));
        assert!(entry.get("default_reasoning_summary").is_none());
        assert!(entry.get("web_search_tool_type").is_none());
        assert_eq!(
            entry["truncation_policy"],
            json!({"mode":"bytes","limit":10000})
        );
        assert!(entry["base_instructions"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));
        assert!(entry.get("effective_context_window_percent").is_none());
        assert!(entry.get("context_window").is_none());
        assert!(entry.get("tool_mode").is_none());
        assert_eq!(entry["include_skills_usage_instructions"], true);
        assert_eq!(entry["include_plugin_usage_instructions"], true);
        assert_eq!(entry["include_apps_usage_instructions"], true);
        // Codex's ModelInfo defaults node_repl_disabled to false. Leave this
        // field absent so gateway models retain the host's native default.
        assert!(entry.get("node_repl_disabled").is_none());
        let bytes = serde_json::to_vec_pretty(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [entry]
        }))
        .unwrap();
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
    }

    #[test]
    fn adding_a_model_preserves_existing_media_mcp_registration() {
        let existing = format!(
            "{CONFIG_BEGIN}\nmodel_catalog_json = \"C:/old/catalog.json\"\n{CONFIG_END}\n\n[mcp_servers.media_generation]\ncommand = \"media-mcp\"\nenabled = true\n"
        );
        let merged = merged_config(
            &existing,
            Path::new("C:/codex/codex-usb-native-model-catalog.json"),
        )
        .unwrap();

        assert!(!merged.contains("C:/old/catalog.json"));
        assert!(merged.contains("[mcp_servers.media_generation]"));
        assert!(merged.contains("command = \"media-mcp\""));
        assert!(merged.contains("enabled = true"));
        assert!(merged
            .contains("model_catalog_json = \"C:/codex/codex-usb-native-model-catalog.json\""));
    }

    #[test]
    fn reattaching_detached_catalog_preserves_media_mcp_and_user_config() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let config_backup = atomic_file::backup_path(&config);
        let catalog_backup = atomic_file::backup_path(&catalog);
        let original_config = b"model = \"keep-me\"\n\n[mcp_servers.media_generation]\ncommand = \"media-mcp\"\nenabled = true\n";
        let original_catalog = serde_json::to_vec(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [conservative_tested_model_entry("vendor/model", None, 1)]
        }))
        .unwrap();
        std::fs::write(&config, original_config).unwrap();
        std::fs::write(&catalog, &original_catalog).unwrap();

        reattach_detached_catalog(
            &config,
            &catalog,
            std::str::from_utf8(original_config).unwrap(),
            Some(original_config),
            None,
            Some(&original_catalog),
            None,
            || Ok(()),
        )
        .unwrap();

        let reattached = std::fs::read_to_string(&config).unwrap();
        assert!(reattached.contains("model = \"keep-me\""));
        assert!(reattached.contains("[mcp_servers.media_generation]"));
        assert!(reattached.contains("command = \"media-mcp\""));
        assert!(reattached.contains("enabled = true"));
        assert!(reattached.contains(CONFIG_BEGIN));
        let catalog_reference = toml_string(&catalog);
        assert!(reattached.contains(catalog_reference.as_str()));
        assert_eq!(std::fs::read(&catalog).unwrap(), original_catalog);
        assert!(!config_backup.exists());
        assert!(!catalog_backup.exists());
    }

    #[test]
    fn legacy_manager_catalog_schema_is_migrated_without_losing_model_metadata() {
        let mut catalog = json!({
            "identity": CATALOG_IDENTITY,
            "models": [{
                "slug": "vendor/legacy-model",
                "display_name": "Legacy model",
                "default_reasoning_summary": null,
                "web_search_tool_type": null,
                "effective_context_window_percent": null,
                "truncation_policy": null
            }]
        });

        assert!(normalize_legacy_model_entries(&mut catalog).unwrap());
        let model = &catalog["models"][0];
        assert_eq!(model["slug"], "vendor/legacy-model");
        assert_eq!(model["display_name"], "Legacy model");
        assert!(model.get("default_reasoning_summary").is_none());
        assert!(model.get("web_search_tool_type").is_none());
        assert!(model.get("effective_context_window_percent").is_none());
        assert_eq!(
            model["truncation_policy"],
            json!({"mode":"bytes","limit":10000})
        );
        assert_eq!(
            model["base_instructions"],
            LEGACY_FALLBACK_MODEL_BASE_INSTRUCTIONS
        );
        assert!(!normalize_legacy_model_entries(&mut catalog).unwrap());
    }

    #[test]
    fn legacy_catalog_migration_preserves_supported_byte_and_token_limits() {
        let mut catalog = json!({
            "identity": CATALOG_IDENTITY,
            "models": [
                {"slug":"vendor/bytes","truncation_policy":{"mode":"bytes","limit":10000}},
                {"slug":"vendor/tokens","truncation_policy":{"mode":"tokens","limit":10000}}
            ]
        });
        assert!(normalize_legacy_model_entries(&mut catalog).unwrap());
        assert_eq!(catalog["models"][0]["truncation_policy"]["mode"], "bytes");
        assert_eq!(catalog["models"][1]["truncation_policy"]["mode"], "tokens");
    }

    #[test]
    fn legacy_catalog_migration_rejects_unknown_truncation_shapes_without_mutating_them() {
        for policy in [
            json!({"mode":"characters","limit":10}),
            json!({"mode":"tokens","limit":0}),
            json!({"mode":"bytes","limit":"10000"}),
        ] {
            let mut catalog = json!({
                "identity": CATALOG_IDENTITY,
                "models": [{"slug":"vendor/model","truncation_policy":policy}]
            });
            let before = catalog.clone();
            assert!(normalize_legacy_model_entries(&mut catalog).is_err());
            assert_eq!(catalog, before);
        }
    }

    fn legacy_capability_entry(model_id: &str) -> Value {
        json!({
            "slug": model_id,
            "display_name": "Keep this display name",
            "description": "Text model supplied by the configured gateway; only one text response was verified.",
            "base_instructions": "You are Codex, a coding agent. Help the user with software engineering tasks by inspecting the workspace, making focused changes, and verifying your work.",
            "input_modalities": ["text"],
            "node_repl_disabled": true,
            "truncation_policy": {"mode": "tokens", "limit": 12345},
            "default_reasoning_level": "high",
            "supported_reasoning_levels": [{"effort": "high", "description": "Keep reasoning"}],
            "priority": 7,
            "unknown_user_field": {"keep": [1, "value", null]}
        })
    }

    #[test]
    fn legacy_capability_template_migrates_known_fields_and_is_idempotent() {
        let original = legacy_capability_entry("vendor/legacy");
        let mut catalog = json!({"models": [original.clone()]});
        assert!(normalize_legacy_model_entries(&mut catalog).unwrap());

        let migrated = &catalog["models"][0];
        assert!(migrated.get("input_modalities").is_none());
        assert!(migrated.get("node_repl_disabled").is_none());
        assert_eq!(migrated["description"], MODEL_DESCRIPTION);
        assert_eq!(migrated["base_instructions"], MODEL_BASE_INSTRUCTIONS);
        let mut restored = migrated.clone();
        for key in [
            "description",
            "base_instructions",
            "input_modalities",
            "node_repl_disabled",
        ] {
            restored[key] = original[key].clone();
        }
        assert_eq!(restored, original);
        let once = catalog.clone();
        assert!(!normalize_legacy_model_entries(&mut catalog).unwrap());
        assert_eq!(catalog, once);
    }

    #[test]
    fn legacy_capability_migration_restores_node_default_only_for_legacy_true() {
        for setting in [Some(json!(true)), Some(json!(false)), None] {
            let mut entry = legacy_capability_entry("vendor/legacy-node-setting");
            let expected_setting = match setting.as_ref() {
                Some(value) if value.as_bool() == Some(true) => None,
                _ => setting.clone(),
            };
            match setting {
                Some(value) => entry["node_repl_disabled"] = value,
                None => {
                    entry.as_object_mut().unwrap().remove("node_repl_disabled");
                }
            }
            let mut catalog = json!({"models": [entry]});

            assert!(normalize_legacy_model_entries(&mut catalog).unwrap());
            assert_eq!(
                catalog["models"][0].get("node_repl_disabled").cloned(),
                expected_setting
            );
            let once = catalog.clone();
            assert!(!normalize_legacy_model_entries(&mut catalog).unwrap());
            assert_eq!(catalog, once);
        }
    }

    #[test]
    fn legacy_capability_migration_skips_each_mismatched_signature_field() {
        for (key, value) in [
            ("description", json!("User description")),
            ("description", Value::Null),
            ("description", json!(42)),
            ("base_instructions", json!("User instructions")),
            ("input_modalities", json!(["text", "image"])),
            ("input_modalities", json!([])),
            ("input_modalities", json!(["text", "text"])),
            ("input_modalities", json!("text")),
            ("input_modalities", Value::Null),
        ] {
            let mut entry = legacy_capability_entry("vendor/edited");
            entry[key] = value;
            let mut catalog = json!({"models": [entry]});
            let before = catalog.clone();
            assert!(
                !normalize_legacy_model_entries(&mut catalog).unwrap(),
                "{key}"
            );
            assert_eq!(catalog, before, "{key}");
        }

        for key in ["description", "input_modalities"] {
            let mut entry = legacy_capability_entry("vendor/missing");
            entry.as_object_mut().unwrap().remove(key);
            let mut catalog = json!({"models": [entry]});
            let before = catalog.clone();
            assert!(
                !normalize_legacy_model_entries(&mut catalog).unwrap(),
                "{key}"
            );
            assert_eq!(catalog, before, "{key}");
        }

        // Missing instructions still receive the original JSON shape repair,
        // but must not make the capability signature match in this or a later run.
        let mut entry = legacy_capability_entry("vendor/missing-instructions");
        entry.as_object_mut().unwrap().remove("base_instructions");
        let mut catalog = json!({"models": [entry.clone()]});
        assert!(normalize_legacy_model_entries(&mut catalog).unwrap());
        entry["base_instructions"] = json!(LEGACY_FALLBACK_MODEL_BASE_INSTRUCTIONS);
        assert_eq!(catalog["models"][0], entry);
        assert!(!normalize_legacy_model_entries(&mut catalog).unwrap());

        for value in [Value::Null, json!(42), json!([])] {
            let mut entry = legacy_capability_entry("vendor/invalid-instructions");
            entry["base_instructions"] = value;
            let mut catalog = json!({"models": [entry]});
            let before = catalog.clone();
            assert!(normalize_legacy_model_entries(&mut catalog).is_err());
            assert_eq!(catalog, before);
        }
    }

    #[test]
    fn legacy_capability_migration_skips_any_present_model_messages() {
        for messages in [
            json!({"instructions_template": "Native template"}),
            json!({}),
            Value::Null,
            json!("opaque"),
        ] {
            let mut entry = legacy_capability_entry("vendor/native-instructions");
            entry["model_messages"] = messages;
            let mut catalog = json!({"models": [entry]});
            let before = catalog.clone();
            assert!(!normalize_legacy_model_entries(&mut catalog).unwrap());
            assert_eq!(catalog, before);
        }
    }

    #[test]
    fn legacy_capability_migration_preserves_all_existing_usage_switch_combinations() {
        let keys = [
            "include_skills_usage_instructions",
            "include_plugin_usage_instructions",
            "include_apps_usage_instructions",
        ];
        // All false, all true, mixed and every partially/fully absent combination.
        for combination in 0..27 {
            let mut entry = legacy_capability_entry("vendor/switches");
            let mut remaining = combination;
            for key in keys {
                match remaining % 3 {
                    1 => {
                        entry[key] = json!(false);
                    }
                    2 => {
                        entry[key] = json!(true);
                    }
                    _ => {}
                }
                remaining /= 3;
            }
            for matches_signature in [true, false] {
                let mut original = entry.clone();
                if !matches_signature {
                    original["description"] = json!("User description");
                }
                let mut catalog = json!({"models": [original.clone()]});
                assert_eq!(
                    normalize_legacy_model_entries(&mut catalog).unwrap(),
                    matches_signature
                );
                for key in keys {
                    assert_eq!(
                        catalog["models"][0].get(key),
                        original.get(key),
                        "{combination}: {key}"
                    );
                }
            }
        }
    }

    #[test]
    fn legacy_capability_migration_changes_only_matching_entries_in_a_mixed_catalog() {
        let mut edited = legacy_capability_entry("vendor/edited");
        edited["base_instructions"] = json!("User instructions");
        let native = conservative_tested_model_entry("vendor/current", None, 2);
        let mut messages = legacy_capability_entry("vendor/messages");
        messages["model_messages"] = json!({});
        let mut catalog = json!({"models": [
            edited.clone(), legacy_capability_entry("vendor/target"),
            native.clone(), messages.clone()
        ]});
        assert!(normalize_legacy_model_entries(&mut catalog).unwrap());
        assert_eq!(catalog["models"][0], edited);
        assert_eq!(catalog["models"][1]["slug"], "vendor/target");
        assert!(catalog["models"][1].get("input_modalities").is_none());
        assert_eq!(catalog["models"][2], native);
        assert_eq!(catalog["models"][3], messages);
    }

    #[test]
    fn legacy_capability_preflight_restores_default_before_reload_and_preserves_mcp_config() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let backup = atomic_file::backup_path(&catalog);
        let config_backup = atomic_file::backup_path(&config);
        let mut config_bytes = managed_catalog_config(home.path());
        config_bytes.extend_from_slice(b"\r\n# Preserve whitespace\r\n[mcp_servers.media_generation]\r\ncommand = \"media-mcp\"\r\nenabled = true\r\n");
        let legacy_bytes = serde_json::to_vec_pretty(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [legacy_capability_entry("vendor/legacy")]
        }))
        .unwrap();
        std::fs::write(&config, &config_bytes).unwrap();
        std::fs::write(&config_backup, b"user config backup").unwrap();
        std::fs::write(&catalog, &legacy_bytes).unwrap();
        let reload_requested = AtomicBool::new(false);

        assert!(preflight_managed_catalog_at_home_with_reload(
            home.path(),
            |_| Ok(()),
            || {
                reload_requested.store(true, AtomicOrdering::Release);
                Ok(())
            },
        )
        .unwrap());
        assert!(reload_requested.load(AtomicOrdering::Acquire));
        let migrated_bytes = std::fs::read(&catalog).unwrap();
        let migrated: Value = serde_json::from_slice(&migrated_bytes).unwrap();
        assert!(migrated["models"][0].get("input_modalities").is_none());
        assert!(migrated["models"][0].get("node_repl_disabled").is_none());
        assert_eq!(migrated["models"][0]["description"], MODEL_DESCRIPTION);
        assert_eq!(std::fs::read(&backup).unwrap(), legacy_bytes);
        let modified = std::fs::metadata(&catalog).unwrap().modified().unwrap();

        assert!(preflight_managed_catalog_at_home_with_reload(
            home.path(),
            |_| Ok(()),
            || panic!("an idempotent preflight must not request another reload"),
        )
        .unwrap());
        assert_eq!(std::fs::read(&catalog).unwrap(), migrated_bytes);
        assert_eq!(
            std::fs::metadata(&catalog).unwrap().modified().unwrap(),
            modified
        );
        assert_eq!(std::fs::read(&backup).unwrap(), legacy_bytes);
        assert_eq!(std::fs::read(&config).unwrap(), config_bytes);
        assert_eq!(
            std::fs::read(&config_backup).unwrap(),
            b"user config backup"
        );
    }

    #[test]
    fn legacy_migration_does_not_write_catalog_when_reload_marker_cannot_be_created() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let mut config_bytes = managed_catalog_config(home.path());
        config_bytes.extend_from_slice(
            b"\n[mcp_servers.media_generation]\ncommand = \"media-mcp\"\nenabled = true\n",
        );
        let original_catalog = serde_json::to_vec(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [legacy_capability_entry("vendor/legacy")]
        }))
        .unwrap();
        std::fs::write(&config, &config_bytes).unwrap();
        std::fs::write(&catalog, &original_catalog).unwrap();

        let result = preflight_managed_catalog_at_home_with_reload(
            home.path(),
            |_| Ok(()),
            || Err(engine("fixture reload marker failure")),
        );

        assert!(result.is_err());
        assert_eq!(std::fs::read(&catalog).unwrap(), original_catalog);
        assert_eq!(std::fs::read(&config).unwrap(), config_bytes);
        assert!(!atomic_file::backup_path(&catalog).exists());
    }

    #[cfg(windows)]
    #[test]
    fn startup_preflight_waits_for_configuration_writer_in_another_process() {
        use std::process::{Command, Stdio};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use std::time::{Duration, Instant};

        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        std::fs::write(
            &catalog,
            serde_json::to_vec(&json!({
                "identity": CATALOG_IDENTITY,
                "models": [legacy_capability_entry("vendor/legacy")]
            }))
            .unwrap(),
        )
        .unwrap();

        let locked_path = home.path().join("writer-locked");
        let waiting_path = home.path().join("preflight-waiting");
        let release_path = home.path().join("writer-release");
        let mutex_name = format!(
            "Local\\CodexUsbModelSelectionTest-{}",
            uuid::Uuid::new_v4().simple()
        );
        let executable = std::env::current_exe().unwrap();
        let mut writer = Command::new(executable)
            .arg("--exact")
            .arg("app::model_catalog::tests::configuration_lock_writer_child_process")
            .arg("--nocapture")
            .env("CODEX_USB_MODEL_CATALOG_LOCK_CHILD", "writer")
            .env("CODEX_USB_MODEL_CATALOG_LOCK_HOME", home.path())
            .env("CODEX_USB_MODEL_CATALOG_MUTEX_NAME", &mutex_name)
            .env("CODEX_USB_MODEL_CATALOG_LOCKED_PATH", &locked_path)
            .env("CODEX_USB_MODEL_CATALOG_RELEASE_PATH", &release_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let lock_deadline = Instant::now() + Duration::from_secs(8);
        while !locked_path.exists() && Instant::now() < lock_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !locked_path.exists() {
            let _ = writer.kill();
            let _ = writer.wait();
            panic!("child manager did not acquire the shared configuration mutex");
        }

        let wait_observed = Arc::new(AtomicBool::new(false));
        let preflight_finished = Arc::new(AtomicBool::new(false));
        let waiting_for_release = waiting_path.clone();
        let release_for_thread = release_path.clone();
        let finished_for_release = Arc::clone(&preflight_finished);
        let release_thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !waiting_for_release.exists()
                && !finished_for_release.load(Ordering::Acquire)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::fs::write(release_for_thread, b"release").unwrap();
        });

        let waiting_for_lock = waiting_path.clone();
        let observed_by_lock = Arc::clone(&wait_observed);
        let mutex_for_lock = mutex_name.clone();
        let result = preflight_managed_catalog_at_home_with_reload_and_lock(
            home.path(),
            |_| Ok(()),
            || Ok(()),
            None,
            move || {
                model_selection_client::lock_configuration_observing_wait(&mutex_for_lock, || {
                    if !observed_by_lock.swap(true, Ordering::AcqRel) {
                        std::fs::write(&waiting_for_lock, b"waiting").unwrap();
                    }
                })
            },
        );
        preflight_finished.store(true, Ordering::Release);
        assert!(result.unwrap());
        assert!(wait_observed.load(Ordering::Acquire));
        release_thread.join().unwrap();
        assert!(writer.wait().unwrap().success());

        let migrated: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        assert_eq!(
            catalog_model_ids(&migrated).unwrap(),
            ["vendor/legacy", "vendor/concurrent-add", "gpt-6.1-terra"]
        );
        assert!(migrated["models"][0].get("node_repl_disabled").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn configuration_lock_writer_child_process() {
        let Some(home) = std::env::var_os("CODEX_USB_MODEL_CATALOG_LOCK_HOME") else {
            return;
        };
        if std::env::var_os("CODEX_USB_MODEL_CATALOG_LOCK_CHILD").as_deref()
            != Some(std::ffi::OsStr::new("writer"))
        {
            return;
        }
        use std::time::{Duration, Instant};

        let home = PathBuf::from(home);
        let locked_path =
            PathBuf::from(std::env::var_os("CODEX_USB_MODEL_CATALOG_LOCKED_PATH").unwrap());
        let release_path =
            PathBuf::from(std::env::var_os("CODEX_USB_MODEL_CATALOG_RELEASE_PATH").unwrap());
        let mutex_name = std::env::var("CODEX_USB_MODEL_CATALOG_MUTEX_NAME").unwrap();
        let _writer_lock =
            model_selection_client::lock_configuration_with_name_for_test(&mutex_name).unwrap();
        std::fs::write(locked_path, b"locked").unwrap();

        let deadline = Instant::now() + Duration::from_secs(20);
        while !release_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(release_path.exists(), "parent did not release child mutex");

        let catalog = catalog_path_for(&home);
        let concurrent_catalog = json!({
            "identity": CATALOG_IDENTITY,
            "models": [
                legacy_capability_entry("vendor/legacy"),
                conservative_tested_model_entry("vendor/concurrent-add", None, 2)
            ]
        });
        std::fs::write(&catalog, serde_json::to_vec(&concurrent_catalog).unwrap()).unwrap();
    }

    #[test]
    fn astra_usb_fresh_migrate_reset_and_preserve_selection() {
        let home = CatalogTempHome::new();
        let dir = home.path();
        let install = dir.join("codex");
        fs::create_dir_all(install.join("resources")).unwrap();
        fs::write(
            install.join("resources/owl-app.ini"),
            "AppVersion=26.1120.50957\n",
        )
        .unwrap();
        let config = config_path_for(dir);
        let catalog = catalog_path_for(dir);
        let original = "model = 'gpt-6.2-sol'\n[mcp_servers.existing]\ncommand = 'keep'\n";
        let prepare = || {
            preflight_managed_catalog_at_home_with_reload_and_lock(
                dir,
                |_| Ok(()),
                || Ok(()),
                Some(&install),
                model_selection_client::lock_configuration,
            )
            .unwrap()
        };
        fs::write(&config, "model_catalog_json='external.json'").unwrap();
        assert!(!prepare());
        assert!(!catalog.exists());
        fs::write(&config, original).unwrap();
        assert!(prepare());
        let before = fs::read(&catalog).unwrap();
        let value: Value = serde_json::from_slice(&before).unwrap();
        let ids = visible_native_ids(&value);
        assert_eq!(ids.len(), 12);
        assert_eq!(ids.iter().filter(|id| *id == ASTRA).count(), 1);
        assert!(fs::read_to_string(&config)
            .unwrap()
            .contains(original.trim()));
        assert!(prepare());
        assert!(fs::read(&catalog).unwrap() == before);
        assert_eq!(catalog_state_for_home(dir).unwrap().model_ids, ids);
        fs::write(&config, original).unwrap();
        assert!(prepare()); // interruption after the catalog was written
        assert_eq!(
            catalog_state_for_home(dir)
                .unwrap()
                .default_model
                .as_deref(),
            Some("gpt-6.2-sol")
        );
        add_tested_model_files(
            dir,
            "vendor/manual",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap();
        assert!(prepare());
        assert!(catalog_state_for_home(dir)
            .unwrap()
            .model_ids
            .iter()
            .any(|id| id == "vendor/manual"));
        set_model_default_at(dir, ASTRA, || Ok(())).unwrap();
        assert_eq!(
            catalog_state_for_home(dir)
                .unwrap()
                .default_model
                .as_deref(),
            Some(ASTRA)
        );
        let mut custom: Value = serde_json::from_slice(&fixture_catalog("vendor/manual")).unwrap();
        let custom_row = custom["models"][0].clone();
        fs::write(&catalog, serde_json::to_vec(&custom).unwrap()).unwrap();
        assert!(prepare());
        custom = serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap();
        assert_eq!(custom["models"][0], custom_row);
        assert!(catalog_model_ids(&custom)
            .unwrap()
            .iter()
            .any(|s| s == ASTRA));
        reset_owned_catalog_at(dir, || Ok(())).unwrap();
        assert!(prepare());
        assert_eq!(
            visible_native_ids(&serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap()),
            ids
        );
    }

    #[test]
    #[ignore = "needs offline bundled CLI in an isolated directory"]
    fn astra_cli_readback() {
        let home = CatalogTempHome::new();
        let dir = home.path();
        let root = dir.join("app");
        fs::create_dir_all(root.join("resources")).unwrap();
        fs::write(
            root.join("resources/owl-app.ini"),
            "AppVersion=26.1120.50957",
        )
        .unwrap();
        let text = b"model = 'gpt-6.2-sol'\n";
        fs::write(config_path_for(dir), text).unwrap();
        seed_astra(dir, &root, text, || Ok(())).unwrap();
        set_model_default_at(dir, ASTRA, || Ok(())).unwrap();
        if let Some(out) = std::env::var_os("ASTRA_QA_DIR") {
            fs::copy(
                catalog_path_for(dir),
                Path::new(&out).join(CATALOG_FILE_NAME),
            )
            .unwrap();
        }
        let output = std::process::Command::new(std::env::var_os("ASTRA_CLI").unwrap())
            .current_dir(dir)
            .env("CODEX_HOME", dir)
            .args(["debug", "models"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let ids = visible_native_ids(&result);
        assert!(ids.iter().any(|s| s == ASTRA));
        assert_eq!(ids.len(), 12);
        println!("50957 visible: {}", ids.join(", "));
    }

    fn managed_catalog_config(home: &Path) -> Vec<u8> {
        let config = config_path_for(home);
        format!(
            "{CONFIG_BEGIN}\n{}\n{CONFIG_END}\n",
            expected_catalog_reference(&config).unwrap()
        )
        .into_bytes()
    }

    fn fixture_catalog(model_id: &str) -> Vec<u8> {
        serde_json::to_vec_pretty(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [conservative_tested_model_entry(model_id, None, 1)]
        }))
        .unwrap()
    }

    #[test]
    fn scoped_default_reset_preserves_profile_inheritance_external_edits_and_other_client() {
        for external in [false, true] {
            let home = CatalogTempHome::new();
            let dir = home.path();
            let path = config_path_for(dir);
            let mut config = managed_catalog_config(dir);
            config.extend_from_slice(b"model = 'inherited' # keep\nprofile = 'work'\n[profiles.work]\nmodel_reasoning_effort = 'high'\n[profiles.private]\nmodel = 'mine'\n");
            fs::write(&path, &config).unwrap();
            fs::write(catalog_path_for(dir), fixture_catalog("gpt-6.1-terra")).unwrap();
            let other = dir.join("claude-profile.json");
            fs::write(&other, b"personal").unwrap();
            set_model_default_at(dir,"gpt-6.1-terra",|| Ok(())).unwrap();
            assert_eq!(catalog_state_for_home(dir).unwrap().default_model.as_deref(), Some("gpt-6.1-terra"));
            if external {
                let changed = fs::read_to_string(&path).unwrap().replace("model = \"gpt-6.1-terra\"", "model = \"external\"");
                fs::write(&path,changed).unwrap();
            }
            reset_owned_catalog_at(dir, || Ok(())).unwrap();
            let text = fs::read_to_string(path).unwrap();
            assert!(text.contains("# keep"));
            let result: toml::Value = toml::from_str(&text).unwrap();
            assert_eq!(result["profiles"]["work"].get("model").and_then(|v|v.as_str()),external.then_some("external"));
            assert_eq!(result["model"].as_str(),Some("inherited"));
            assert_eq!(result["profiles"]["private"]["model"].as_str(),Some("mine"));
            assert_eq!(fs::read(other).unwrap(),b"personal");
        }
    }

    #[test]
    fn bundled_terra_migrates_old_catalog_once_without_changing_selection_or_entries() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let mut config_bytes = managed_catalog_config(home.path());
        config_bytes.extend_from_slice(b"model = \"gpt-6.1-sol\"\nmodel_reasoning_effort = \"high\"\n[profiles.kept]\nmodel = \"vendor/custom\"\n[mcp_servers.media_generation]\ncommand = \"unchanged\"\nenabled = true\n");
        std::fs::write(&config, &config_bytes).unwrap();
        let before = fixture_catalog("gpt-6.1-sol");
        std::fs::write(&catalog, &before).unwrap();
        let original: Value = serde_json::from_slice(&before).unwrap();
        let reloads = std::cell::Cell::new(0);
        for _ in 0..2 {
            preflight_managed_catalog_at_home_with_reload(
                home.path(),
                |_| Ok(()),
                || {
                    reloads.set(reloads.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
        }
        let result: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        assert_eq!(result["models"].as_array().unwrap().len(), 2);
        assert_eq!(result["models"][0], original["models"][0]);
        let native: Value =
            serde_json::from_str(include_str!("bundled_gpt_6_1_terra.json")).unwrap();
        assert_eq!(result["models"][1], native);
        assert_eq!(native["slug"], "gpt-6.1-terra");
        assert_eq!(native["visibility"], "list");
        assert_eq!(native["node_repl_disabled"], false);
        assert_eq!(reloads.get(), 1);
        assert_eq!(std::fs::read(&config).unwrap(), config_bytes);
        assert_eq!(
            std::fs::read(atomic_file::backup_path(&catalog)).unwrap(),
            before
        );
    }

    #[test]
    fn bundled_terra_preserves_existing_terra_and_does_not_create_or_reattach_catalogs() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        assert!(!preflight_managed_catalog_at_home(home.path(), |_| Ok(())).unwrap());
        assert!(!catalog.exists());
        let mut existing: Value =
            serde_json::from_slice(&fixture_catalog("gpt-6.1-terra")).unwrap();
        existing["models"][0]["display_name"] = json!("My Terra");
        existing["models"][0]["visibility"] = json!("hide");
        let bytes = serde_json::to_vec_pretty(&existing).unwrap();
        std::fs::write(&catalog, &bytes).unwrap();
        for text in [
            b"model = \"gpt-6.1-sol\"\n".as_slice(),
            b"model_catalog_json = \"user-owned.json\"\n".as_slice(),
        ] {
            std::fs::write(&config, text).unwrap();
            assert!(!preflight_managed_catalog_at_home(home.path(), |_| Ok(())).unwrap());
            assert_eq!(std::fs::read(&catalog).unwrap(), bytes);
            assert_eq!(std::fs::read(&config).unwrap(), text);
        }
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        assert!(preflight_managed_catalog_at_home_with_reload(
            home.path(),
            |_| Ok(()),
            || { panic!("existing Terra must not be overwritten or trigger a reload") }
        )
        .unwrap());
        assert_eq!(std::fs::read(&catalog).unwrap(), bytes);
    }

    #[test]
    #[ignore = "requires an isolated USB_TERRA_ACCEPTANCE_HOME fixture"]
    fn bundled_terra_real_fixture_preflight() {
        let home = PathBuf::from(std::env::var_os("USB_TERRA_ACCEPTANCE_HOME").unwrap());
        let config = config_path_for(&home);
        let before = std::fs::read(&config).unwrap();
        assert!(preflight_managed_catalog_at_home(&home, |_| Ok(())).unwrap());
        assert_eq!(std::fs::read(&config).unwrap(), before);
        let first = std::fs::read(catalog_path_for(&home)).unwrap();
        assert!(preflight_managed_catalog_at_home_with_reload(
            &home,
            |_| Ok(()),
            || { panic!("a second startup must not rewrite the migrated catalog") }
        )
        .unwrap());
        assert_eq!(std::fs::read(catalog_path_for(&home)).unwrap(), first);
    }

    #[test]
    fn bundled_terra_add_failure_never_restores_an_older_backup_over_valid_settings() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        let mut value: Value = serde_json::from_slice(&fixture_catalog("vendor/current")).unwrap();
        value["models"][0]["base_instructions"] = json!("x".repeat(CATALOG_LIMIT - 4096));
        let current = serde_json::to_vec(&value).unwrap();
        assert!(current.len() < CATALOG_LIMIT);
        let old = fixture_catalog("vendor/older");
        std::fs::write(&catalog, &current).unwrap();
        std::fs::write(atomic_file::backup_path(&catalog), &old).unwrap();
        assert!(preflight_managed_catalog_at_home(home.path(), |_| Ok(())).is_err());
        assert_eq!(std::fs::read(&catalog).unwrap(), current);
        assert_eq!(
            std::fs::read(atomic_file::backup_path(&catalog)).unwrap(),
            old
        );
    }

    fn fixture_native_catalog(model_ids: &[&str]) -> Value {
        json!({
            "identity": CATALOG_IDENTITY,
            "models": model_ids.iter().enumerate().map(|(index, id)| {
                conservative_tested_model_entry(id, None, index + 1)
            }).collect::<Vec<_>>()
        })
    }

    #[test]
    fn duplicate_add_is_noop_and_preserves_existing_entry_and_order() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        let mut custom = conservative_tested_model_entry("vendor/existing", None, 1);
        custom["description"] = json!("keep this user-visible description");
        let second = conservative_tested_model_entry("vendor/other", None, 2);
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["low".into(), "high".into()],
            default_effort: "high".into(),
        };

        let original_catalog = serde_json::to_vec_pretty(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [custom, second]
        }))
        .unwrap();
        std::fs::write(&catalog, &original_catalog).unwrap();

        let result = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/existing",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Ok(()),
            || Ok(()),
            || {},
            || Ok(()),
        )
        .unwrap();

        assert_eq!(result.status, "already_added");
        let saved: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        let original: Value = serde_json::from_slice(&original_catalog).unwrap();
        assert_eq!(saved, original);
    }

    #[test]
    fn duplicate_add_does_not_persist_legacy_capability_migration() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let config_backup = atomic_file::backup_path(&config);
        let catalog_backup = atomic_file::backup_path(&catalog);
        let mut config_bytes = managed_catalog_config(home.path());
        config_bytes.extend_from_slice(
            b"\n[mcp_servers.media_generation]\ncommand = \"media-mcp\"\nenabled = true\n",
        );
        let original = serde_json::to_vec(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [legacy_capability_entry("vendor/existing")]
        }))
        .unwrap();
        std::fs::write(&config, &config_bytes).unwrap();
        std::fs::write(&catalog, &original).unwrap();
        std::fs::write(&config_backup, b"keep config backup").unwrap();
        std::fs::write(&catalog_backup, &original).unwrap();
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["high".into()],
            default_effort: "high".into(),
        };

        let result = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/existing",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || panic!("duplicate Add must not load a native catalog"),
            |_| panic!("duplicate Add must not validate with the CLI"),
            || Ok(()),
            || panic!("duplicate Add must not commit"),
            || panic!("duplicate Add must not mark a restart"),
        )
        .unwrap();

        assert_eq!(result.status, "already_added");
        assert_eq!(std::fs::read(&catalog).unwrap(), original);
        assert_eq!(std::fs::read(&config).unwrap(), config_bytes);
        assert_eq!(std::fs::read(&catalog_backup).unwrap(), original);
        assert_eq!(
            std::fs::read(&config_backup).unwrap(),
            b"keep config backup"
        );
    }

    #[test]
    fn incompatible_global_reasoning_effort_is_preserved_when_activating_catalog() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = b"model_reasoning_effort = \"none\"\n";
        std::fs::write(&config, original).unwrap();
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into()],
            default_effort: "medium".into(),
        };

        let result = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/model",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Ok(()),
            || Ok(()),
            || {},
            || Ok(()),
        );

        assert_eq!(result.unwrap().status, "applied_restart_pending");
        let saved_config = std::fs::read_to_string(&config).unwrap();
        assert!(saved_config.contains("model_reasoning_effort = \"none\""));
        assert!(saved_config.contains(CONFIG_BEGIN));
        assert!(saved_config.contains(CONFIG_END));
        let saved: Value =
            serde_json::from_slice(&std::fs::read(catalog_path_for(home.path())).unwrap()).unwrap();
        assert_eq!(saved["models"][0]["slug"], "vendor/model");
    }

    #[test]
    fn compatible_global_reasoning_effort_is_preserved_when_adding_model() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = format!(
            "model_reasoning_effort = \"medium\"\n{}",
            String::from_utf8(managed_catalog_config(home.path())).unwrap()
        );
        std::fs::write(&config, original.as_bytes()).unwrap();
        std::fs::write(
            catalog_path_for(home.path()),
            serde_json::to_vec_pretty(&fixture_native_catalog(&["gpt-5", "vendor/legacy"]))
                .unwrap(),
        )
        .unwrap();
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into(), "high".into()],
            default_effort: "medium".into(),
        };

        let result = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/model",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Ok(()),
            || Ok(()),
            || {},
            || Ok(()),
        )
        .unwrap();

        assert_eq!(result.status, "applied_restart_pending");
        assert_eq!(std::fs::read(&config).unwrap(), original.as_bytes());
        let saved: Value =
            serde_json::from_slice(&std::fs::read(catalog_path_for(home.path())).unwrap()).unwrap();
        let models = saved["models"].as_array().unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["slug"], "gpt-5");
        assert_eq!(models[1]["slug"], "vendor/legacy");
        assert_eq!(models[2]["slug"], "vendor/model");
        assert_eq!(models[2]["default_reasoning_level"], "medium");
    }

    #[test]
    fn non_string_global_reasoning_effort_is_preserved_when_activating_catalog() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = b"model_reasoning_effort = 3\n";
        std::fs::write(&config, original).unwrap();
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into()],
            default_effort: "medium".into(),
        };

        let result = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/model",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Ok(()),
            || Ok(()),
            || {},
            || Ok(()),
        );

        assert_eq!(result.unwrap().status, "applied_restart_pending");
        let saved_config = std::fs::read_to_string(&config).unwrap();
        assert!(saved_config.contains("model_reasoning_effort = 3"));
        assert!(saved_config.contains(CONFIG_BEGIN));
        assert!(saved_config.contains(CONFIG_END));
        let saved: Value =
            serde_json::from_slice(&std::fs::read(catalog_path_for(home.path())).unwrap()).unwrap();
        assert_eq!(saved["models"][0]["slug"], "vendor/model");
    }

    #[test]
    fn model_specific_unsupported_effort_cannot_be_injected_into_catalog_evidence() {
        let home = CatalogTempHome::new();
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["none".into()],
            default_effort: "none".into(),
        };

        let result = add_tested_model_files_with_reasoning(
            home.path(),
            "claude-opus-5-5",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Ok(()),
            || Ok(()),
            || {},
            || Ok(()),
        );

        assert!(result.unwrap_err().to_string().contains("思考档位证据无效"));
        assert!(!catalog_path_for(home.path()).exists());
    }

    #[test]
    fn proof_expiring_at_write_boundary_blocks_first_catalog_write() {
        let home = CatalogTempHome::new();
        let committed = std::sync::atomic::AtomicBool::new(false);
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into()],
            default_effort: "medium".into(),
        };
        let result = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/model",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Ok(()),
            || Err(engine("fixture proof expired")),
            || committed.store(true, AtomicOrdering::Release),
            || Ok(()),
        );

        assert!(result.is_err());
        assert!(!committed.load(AtomicOrdering::Acquire));
        assert!(!catalog_path_for(home.path()).exists());
        assert!(!config_path_for(home.path()).exists());
    }

    #[test]
    fn add_and_reset_are_serialized_at_the_real_catalog_file_transaction_boundary() {
        let home = CatalogTempHome::new();
        let home_for_add = home.0.clone();
        let home_for_reset = home.0.clone();
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into()],
            default_effort: "medium".into(),
        };
        let cancelled = AtomicBool::new(false);
        let commit_started = Arc::new(AtomicBool::new(false));
        let commit_started_for_add = commit_started.clone();
        let (at_consume_tx, at_consume_rx) = std::sync::mpsc::channel();
        let (release_add_tx, release_add_rx) = std::sync::mpsc::channel();
        let add = std::thread::spawn(move || {
            add_tested_model_files_with_reasoning(
                &home_for_add,
                "vendor/transaction-race",
                None,
                &reasoning,
                &cancelled,
                || Ok(true),
                || Ok(empty_native_catalog()),
                |_| Ok(()),
                || {
                    at_consume_tx.send(()).unwrap();
                    release_add_rx.recv().unwrap();
                    Ok(())
                },
                || commit_started_for_add.store(true, AtomicOrdering::Release),
                || Ok(()),
            )
        });
        at_consume_rx.recv().unwrap();

        let (reset_waiting_tx, reset_waiting_rx) = std::sync::mpsc::channel();
        let reset = std::thread::spawn(move || {
            // Prove the real reset path is queued behind the Add's FILE_LOCK,
            // then let it run through reset_owned_catalog_at after Add releases.
            loop {
                match FILE_LOCK.try_lock() {
                    Err(std::sync::TryLockError::WouldBlock) => break,
                    Err(std::sync::TryLockError::Poisoned(_)) => break,
                    Ok(guard) => drop(guard),
                }
                std::thread::yield_now();
            }
            reset_waiting_tx.send(()).unwrap();
            reset_owned_catalog_at(&home_for_reset, || Ok(()))
        });
        reset_waiting_rx.recv().unwrap();
        release_add_tx.send(()).unwrap();

        let added = add.join().unwrap().unwrap();
        let reset = reset.join().unwrap().unwrap();
        assert_eq!(added.status, "applied_restart_pending");
        assert!(commit_started.load(AtomicOrdering::Acquire));
        assert_eq!(reset.status, "applied_restart_pending");
        let final_state = catalog_state_for_home(home.path()).unwrap();
        assert!(!final_state
            .model_ids
            .iter()
            .any(|model_id| model_id == "vendor/transaction-race"));
    }

    #[test]
    fn already_added_consumes_one_time_proof_without_rewriting_catalog() {
        let home = CatalogTempHome::new();
        let cancelled = AtomicBool::new(false);
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into()],
            default_effort: "medium".into(),
        };
        add_tested_model_files_with_validator(
            home.path(),
            "vendor/existing",
            None,
            &cancelled,
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Ok(()),
            || {},
            || Ok(()),
        )
        .unwrap();
        let catalog_path = catalog_path_for(home.path());
        let before = std::fs::read(&catalog_path).unwrap();
        let consumed = AtomicBool::new(false);
        let commit_started = AtomicBool::new(false);

        let report = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/existing",
            None,
            &reasoning,
            &cancelled,
            || Ok(true),
            || panic!("existing catalog must not be reseeded"),
            |_| Ok(()),
            || {
                consumed.store(true, AtomicOrdering::Release);
                Ok(())
            },
            || commit_started.store(true, AtomicOrdering::Release),
            || Ok(()),
        )
        .unwrap();

        assert_eq!(report.status, "already_added");
        assert!(consumed.load(AtomicOrdering::Acquire));
        assert!(!commit_started.load(AtomicOrdering::Acquire));
        assert_eq!(std::fs::read(&catalog_path).unwrap(), before);
    }

    #[test]
    fn detached_duplicate_is_reattached_without_rewriting_catalog() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let original_config = b"model = \"keep-me\"\n\n[mcp_servers.media_generation]\ncommand = \"media-mcp\"\nenabled = true\n";
        let original_catalog = serde_json::to_vec(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [conservative_tested_model_entry("vendor/existing", None, 1)]
        }))
        .unwrap();
        std::fs::write(&config, original_config).unwrap();
        std::fs::write(&catalog, &original_catalog).unwrap();
        let consumed = AtomicBool::new(false);
        let commit_started = AtomicBool::new(false);
        let reasoning = crate::app::gateway_model_probe::ReasoningEvidence {
            efforts: vec!["medium".into()],
            default_effort: "medium".into(),
        };

        let report = add_tested_model_files_with_reasoning(
            home.path(),
            "vendor/existing",
            None,
            &reasoning,
            &AtomicBool::new(false),
            || Ok(true),
            || panic!("a valid detached catalog must not be reseeded"),
            |_| Ok(()),
            || {
                consumed.store(true, AtomicOrdering::Release);
                Ok(())
            },
            || commit_started.store(true, AtomicOrdering::Release),
            || Ok(()),
        )
        .unwrap();

        assert_eq!(report.status, "applied_restart_pending");
        assert!(consumed.load(AtomicOrdering::Acquire));
        assert!(commit_started.load(AtomicOrdering::Acquire));
        let reattached = std::fs::read_to_string(&config).unwrap();
        assert!(reattached.contains("model = \"keep-me\""));
        assert!(reattached.contains("[mcp_servers.media_generation]"));
        assert!(reattached.contains("enabled = true"));
        assert!(reattached.contains(CONFIG_BEGIN));
        assert_eq!(std::fs::read(&catalog).unwrap(), original_catalog);
    }

    #[test]
    fn startup_catalog_gate_rejects_wrong_identity_duplicate_and_invalid_model_ids() {
        let cases = [
            json!({"identity":"some-other-tool", "models":[{"slug":"vendor/model"}]}),
            json!({"identity":CATALOG_IDENTITY, "models":[{"slug":"vendor/model"},{"slug":"vendor/model"}]}),
            json!({"identity":CATALOG_IDENTITY, "models":[{"slug":"not a safe model id"}]}),
        ];
        for value in cases {
            let bytes = serde_json::to_vec(&value).unwrap();
            assert!(validated_catalog_candidate(&bytes, &|_| Ok(())).is_err());
        }
    }

    #[test]
    fn startup_preflight_strips_bom_only_after_candidate_validation() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        let good = fixture_catalog("vendor/model");
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(&good);
        std::fs::write(&catalog, &with_bom).unwrap();

        let expected = with_bundled_defaults(good.clone(), false).unwrap();
        let validated = preflight_managed_catalog_at_home(home.path(), |bytes| {
            assert_eq!(bytes, good.as_slice());
            Ok(())
        })
        .unwrap();

        assert!(validated);
        assert_eq!(std::fs::read(&catalog).unwrap(), expected);
        assert_eq!(
            std::fs::read(atomic_file::backup_path(&catalog)).unwrap(),
            with_bom
        );
    }

    #[test]
    fn startup_preflight_migrates_legacy_manager_catalog_before_codex_launch() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog_path = catalog_path_for(home.path());
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        let legacy = json!({
            "identity": CATALOG_IDENTITY,
            "models": [{
                "slug": "vendor/legacy-model",
                "display_name": "Legacy model",
                "default_reasoning_summary": null,
                "web_search_tool_type": null,
                "effective_context_window_percent": null,
                "truncation_policy": null
            }]
        });
        let legacy_bytes = serde_json::to_vec_pretty(&legacy).unwrap();
        std::fs::write(&catalog_path, &legacy_bytes).unwrap();

        assert!(preflight_managed_catalog_at_home(home.path(), |_| Ok(())).unwrap());

        let migrated: Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        assert_eq!(migrated["models"][0]["slug"], "vendor/legacy-model");
        assert_eq!(
            migrated["models"][0]["truncation_policy"],
            json!({"mode":"bytes","limit":10000})
        );
        assert_eq!(
            migrated["models"][0]["base_instructions"],
            LEGACY_FALLBACK_MODEL_BASE_INSTRUCTIONS
        );
        assert!(migrated["models"][0]
            .get("default_reasoning_summary")
            .is_none());
        assert!(migrated["models"][0].get("web_search_tool_type").is_none());
        assert!(migrated["models"][0]
            .get("effective_context_window_percent")
            .is_none());
        assert_eq!(
            std::fs::read(atomic_file::backup_path(&catalog_path)).unwrap(),
            legacy_bytes
        );
    }

    #[test]
    fn startup_preflight_restores_only_a_locally_validated_manager_backup() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let backup = atomic_file::backup_path(&catalog);
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        let good = fixture_catalog("vendor/known-good");
        let rejected = b"{invalid current catalog";
        std::fs::write(&catalog, rejected).unwrap();
        std::fs::write(&backup, &good).unwrap();

        preflight_managed_catalog_at_home(home.path(), |bytes| {
            let value: Value =
                serde_json::from_slice(bytes).map_err(|_| engine("fixture rejected"))?;
            if value["models"][0]["slug"] == "vendor/known-good" {
                Ok(())
            } else {
                Err(engine("fixture rejected"))
            }
        })
        .unwrap();

        let expected = with_bundled_defaults(good.clone(), false).unwrap();
        assert_eq!(std::fs::read(&catalog).unwrap(), expected);
        assert_eq!(std::fs::read(&backup).unwrap(), good);
    }

    #[test]
    fn bom_repair_preserves_an_unowned_adjacent_backup() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let backup = atomic_file::backup_path(&catalog);
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        let good = fixture_catalog("vendor/model");
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(&good);
        let unowned_backup = b"user-owned neighboring backup";
        std::fs::write(&catalog, &with_bom).unwrap();
        std::fs::write(&backup, unowned_backup).unwrap();

        preflight_managed_catalog_at_home(home.path(), |_| Ok(())).unwrap();

        let expected = with_bundled_defaults(good.clone(), false).unwrap();
        assert_eq!(std::fs::read(&catalog).unwrap(), expected);
        assert_eq!(std::fs::read(&backup).unwrap(), unowned_backup);
    }

    #[test]
    fn startup_preflight_keeps_unrecoverable_and_external_catalogs_untouched() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let backup = atomic_file::backup_path(&catalog);
        let rejected = b"{invalid catalog";
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        std::fs::write(&catalog, rejected).unwrap();
        std::fs::write(&backup, b"also invalid").unwrap();

        assert!(
            preflight_managed_catalog_at_home(home.path(), |_| Err(engine("fixture rejected")))
                .is_err()
        );
        assert_eq!(std::fs::read(&catalog).unwrap(), rejected);
        assert_eq!(std::fs::read(&backup).unwrap(), b"also invalid");

        std::fs::write(&config, b"model_catalog_json = \"user-owned.json\"\n").unwrap();
        let before = std::fs::read(&catalog).unwrap();
        assert!(!preflight_managed_catalog_at_home(home.path(), |_| {
            panic!("external catalog must not be modified or validated")
        })
        .unwrap());
        assert_eq!(std::fs::read(&catalog).unwrap(), before);
    }

    #[test]
    fn startup_preflight_rejects_catalog_changed_during_cli_validation() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        let good = fixture_catalog("vendor/model");
        std::fs::write(&catalog, &good).unwrap();

        let result = preflight_managed_catalog_at_home(home.path(), |_| {
            std::fs::write(&catalog, b"external concurrent change")
                .map_err(|_| engine("fixture write failed"))?;
            Ok(())
        });

        assert!(result.is_err());
        assert_eq!(
            std::fs::read(&catalog).unwrap(),
            b"external concurrent change"
        );
    }

    #[test]
    fn startup_preflight_rejects_manager_ownership_revoked_during_validation() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let original_config = managed_catalog_config(home.path());
        let good = fixture_catalog("vendor/model");
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(&good);
        std::fs::write(&config, &original_config).unwrap();
        std::fs::write(&catalog, &with_bom).unwrap();

        let result = preflight_managed_catalog_at_home(home.path(), |_| {
            std::fs::write(&config, b"model_catalog_json = \"user-owned.json\"\n")
                .map_err(|_| engine("fixture config edit failed"))?;
            Ok(())
        });

        assert!(result.is_err());
        assert_eq!(
            std::fs::read(&config).unwrap(),
            b"model_catalog_json = \"user-owned.json\"\n"
        );
        assert_eq!(std::fs::read(&catalog).unwrap(), with_bom);
    }

    #[test]
    fn rejected_catalog_candidate_does_not_cross_commit_boundary() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = b"model = \"keep-me\"\n";
        std::fs::write(&config, original).unwrap();
        let committed = AtomicBool::new(false);
        let result = add_tested_model_files_with_validator(
            home.path(),
            "vendor/model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(empty_native_catalog()),
            |_| Err(engine("fixture Codex CLI schema rejection")),
            || committed.store(true, AtomicOrdering::Release),
            || Ok(()),
        );

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("fixture Codex CLI schema rejection"));
        assert!(!committed.load(AtomicOrdering::Acquire));
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!catalog_path_for(home.path()).exists());
    }

    #[test]
    fn add_rejects_preexisting_duplicate_model_ids_without_writes() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let duplicate = serde_json::to_vec(&json!({
            "identity": CATALOG_IDENTITY,
            "models": [
                conservative_tested_model_entry("vendor/duplicate", None, 1),
                conservative_tested_model_entry("vendor/duplicate", None, 2),
            ]
        }))
        .unwrap();
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        std::fs::write(&catalog, &duplicate).unwrap();
        let committed = AtomicBool::new(false);

        let result = add_tested_model_files(
            home.path(),
            "vendor/new-model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || committed.store(true, AtomicOrdering::Release),
            || Ok(()),
        );

        assert!(result.unwrap_err().to_string().contains("重复模型标识"));
        assert!(!committed.load(AtomicOrdering::Acquire));
        assert_eq!(std::fs::read(&catalog).unwrap(), duplicate);
        assert_eq!(
            std::fs::read(&config).unwrap(),
            managed_catalog_config(home.path())
        );
    }

    #[test]
    fn reset_clears_owned_catalog_even_when_sidecar_is_corrupt_and_preserves_sidecar_bytes() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let catalog_backup = atomic_file::backup_path(&catalog);
        let sidecar = home.path().join(SIDECAR_FILE_NAME);
        let sidecar_backup = atomic_file::backup_path(&sidecar);
        let corrupt_sidecar = b"{corrupt sidecar bytes";
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        std::fs::write(&catalog, fixture_catalog("vendor/old-model")).unwrap();
        std::fs::write(&catalog_backup, fixture_catalog("vendor/older-model")).unwrap();
        std::fs::write(&sidecar, corrupt_sidecar).unwrap();
        std::fs::write(&sidecar_backup, b"foreign sidecar backup").unwrap();

        let result = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();

        assert_eq!(result.status, "applied_restart_pending");
        assert!(!std::fs::read_to_string(&config)
            .unwrap()
            .contains(CONFIG_BEGIN));
        let cleared: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        assert!(catalog_model_ids(&cleared).unwrap().is_empty());
        assert!(!catalog_backup.exists());
        assert_eq!(std::fs::read(&sidecar).unwrap(), corrupt_sidecar);
        assert_eq!(
            std::fs::read(&sidecar_backup).unwrap(),
            b"foreign sidecar backup"
        );
        assert!(!reset_pending_path(home.path()).exists());

        let added = add_tested_model_files_with_validator(
            home.path(),
            "vendor/new-model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(fixture_native_catalog(&["gpt-native"])),
            |_| Ok(()),
            || {},
            || Ok(()),
        )
        .unwrap();
        assert_eq!(added.model_ids, ["gpt-native", "vendor/new-model"]);
        let active: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        assert_eq!(
            catalog_model_ids(&active).unwrap(),
            ["gpt-native", "vendor/new-model"]
        );
    }

    #[test]
    fn reset_preserves_unknown_catalog_bytes_and_pending_marker_blocks_add() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let backup = atomic_file::backup_path(&catalog);
        let unknown = b"{foreign catalog data";
        let owned_backup = fixture_catalog("vendor/old-backup");
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        std::fs::write(&catalog, unknown).unwrap();
        std::fs::write(&backup, &owned_backup).unwrap();

        let reset = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();

        assert_eq!(reset.status, "applied_restart_pending");
        assert_eq!(std::fs::read(&catalog).unwrap(), unknown);
        assert!(!backup.exists());
        assert!(!std::fs::read_to_string(&config)
            .unwrap()
            .contains(CONFIG_BEGIN));
        assert_eq!(
            std::fs::read(reset_pending_path(home.path())).unwrap(),
            RESET_PENDING_CONTENTS
        );
        let initial_called = AtomicBool::new(false);
        let add = add_tested_model_files_with_validator(
            home.path(),
            "vendor/new-model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || {
                initial_called.store(true, AtomicOrdering::Release);
                Ok(fixture_native_catalog(&["gpt-native"]))
            },
            |_| Ok(()),
            || {},
            || Ok(()),
        );
        assert!(add.unwrap_err().to_string().contains("恢复默认"));
        assert!(!initial_called.load(AtomicOrdering::Acquire));

        fs::remove_file(&catalog).unwrap();
        let finished = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();
        assert_eq!(finished.status, "applied_restart_pending");
        assert!(!reset_pending_path(home.path()).exists());
        let recovered = add_tested_model_files_with_validator(
            home.path(),
            "vendor/new-model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || Ok(fixture_native_catalog(&["gpt-native"])),
            |_| Ok(()),
            || {},
            || Ok(()),
        )
        .unwrap();
        assert_eq!(recovered.model_ids, ["gpt-native", "vendor/new-model"]);
    }

    #[test]
    fn reset_config_write_failure_keeps_catalog_and_backup_and_add_is_blocked() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let backup = atomic_file::backup_path(&catalog);
        let config_before = managed_catalog_config(home.path());
        let catalog_before = fixture_catalog("vendor/old-model");
        let backup_before = fixture_catalog("vendor/backup-model");
        std::fs::write(&config, &config_before).unwrap();
        std::fs::write(&catalog, &catalog_before).unwrap();
        std::fs::write(&backup, &backup_before).unwrap();
        let failed = reset_owned_catalog_at_with_ops(
            home.path(),
            || Ok(()),
            |path, bytes| {
                if path == config {
                    Err(std::io::Error::other("injected config replace failure"))
                } else {
                    atomic_file::write_atomic_preserving_backup(path, bytes)
                }
            },
            |path| fs::remove_file(path),
        );

        assert!(failed.is_err());
        assert_eq!(std::fs::read(&config).unwrap(), config_before);
        assert_eq!(std::fs::read(&catalog).unwrap(), catalog_before);
        assert_eq!(std::fs::read(&backup).unwrap(), backup_before);
        assert_eq!(
            std::fs::read(reset_pending_path(home.path())).unwrap(),
            RESET_PENDING_CONTENTS
        );
        assert!(add_tested_model_files(
            home.path(),
            "vendor/new-model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap_err()
        .to_string()
        .contains("恢复默认"));

        let retry = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();
        assert_eq!(retry.status, "applied_restart_pending");
        assert!(!reset_pending_path(home.path()).exists());
    }

    #[test]
    fn reset_catalog_cleanup_failure_leaves_native_config_and_blocks_add_until_retry() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let catalog_before = fixture_catalog("vendor/old-model");
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        std::fs::write(&catalog, &catalog_before).unwrap();
        let failed = reset_owned_catalog_at_with_ops(
            home.path(),
            || Ok(()),
            |path, bytes| {
                if path == catalog.as_path() {
                    Err(std::io::Error::other("injected catalog cleanup failure"))
                } else {
                    atomic_file::write_atomic_preserving_backup(path, bytes)
                }
            },
            |path| fs::remove_file(path),
        );

        assert!(failed.is_err());
        assert!(!std::fs::read_to_string(&config)
            .unwrap()
            .contains(CONFIG_BEGIN));
        assert_eq!(std::fs::read(&catalog).unwrap(), catalog_before);
        assert_eq!(
            std::fs::read(reset_pending_path(home.path())).unwrap(),
            RESET_PENDING_CONTENTS
        );
        assert!(add_tested_model_files(
            home.path(),
            "vendor/new-model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap_err()
        .to_string()
        .contains("恢复默认"));

        let retry = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();
        assert_eq!(retry.status, "applied_restart_pending");
        assert!(!reset_pending_path(home.path()).exists());
        let cleared: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        assert!(catalog_model_ids(&cleared).unwrap().is_empty());
    }

    #[test]
    fn reset_restart_marker_failure_preserves_intent_and_retries_on_next_reset() {
        use std::cell::Cell;

        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        std::fs::write(&config, managed_catalog_config(home.path())).unwrap();
        std::fs::write(&catalog, fixture_catalog("vendor/old-model")).unwrap();

        let first = reset_owned_catalog_at(home.path(), || {
            Err(engine("injected restart marker failure"))
        })
        .unwrap();

        assert_eq!(first.status, "applied_restart_pending");
        assert!(!std::fs::read_to_string(&config)
            .unwrap()
            .contains(CONFIG_BEGIN));
        assert_eq!(
            std::fs::read(reset_pending_path(home.path())).unwrap(),
            RESET_PENDING_CONTENTS
        );
        assert!(add_tested_model_files(
            home.path(),
            "vendor/new-model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap_err()
        .to_string()
        .contains("恢复默认"));

        let retried_marker = Cell::new(false);
        let retry = reset_owned_catalog_at(home.path(), || {
            retried_marker.set(true);
            Ok(())
        })
        .unwrap();

        assert!(retried_marker.get(), "retry must persist restart intent");
        assert_eq!(retry.status, "applied_restart_pending");
        assert!(!reset_pending_path(home.path()).exists());
        let cleared: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        assert!(catalog_model_ids(&cleared).unwrap().is_empty());
    }

    #[test]
    fn reset_is_idempotent_with_malformed_orphan_catalog() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let invalid_bytes = b"{malformed orphan catalog";
        std::fs::write(&config, b"model = \"keep-me\"\n").unwrap();
        std::fs::write(&catalog, invalid_bytes).unwrap();

        let result = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();

        assert_eq!(result.status, "already_native");
        assert_eq!(std::fs::read(&config).unwrap(), b"model = \"keep-me\"\n");
        assert_eq!(std::fs::read(&catalog).unwrap(), invalid_bytes);
    }

    #[test]
    fn reset_clears_valid_detached_catalog_and_its_recovery_copy() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let backup = atomic_file::backup_path(&catalog);
        std::fs::write(&config, b"model = \"keep-me\"\n").unwrap();
        std::fs::write(&catalog, fixture_catalog("vendor/old-model")).unwrap();
        std::fs::write(&backup, fixture_catalog("vendor/older-model")).unwrap();

        let reset = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();

        assert_eq!(reset.status, "already_native");
        let value: Value = serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        assert!(catalog_model_ids(&value).unwrap().is_empty());
        assert!(!backup.exists());
        assert_eq!(std::fs::read(&config).unwrap(), b"model = \"keep-me\"\n");
    }

    #[test]
    fn external_model_catalog_override_and_invalid_toml_fail_closed_semantically() {
        let config = std::env::temp_dir()
            .join("codex-selective-test")
            .join("config.toml");
        let external = "model = \"keep-me\"\n\"model_catalog_json\" = \"user.json\"\n";
        assert!(cleaned_config_without_external_catalog(external, &config).is_err());
        assert!(cleaned_config_without_external_catalog("model = [\n", &config).is_err());
        let unrelated_table = "[other]\nmodel_catalog_json = \"not-the-root-setting\"\n";
        assert!(cleaned_config_without_external_catalog(unrelated_table, &config).is_ok());
    }

    #[test]
    fn owned_catalog_reference_is_removed_without_changing_other_toml() {
        let config = std::env::temp_dir()
            .join("codex-selective-test")
            .join("config.toml");
        let expected = expected_catalog_reference(&config).unwrap();
        let original = format!(
            "model = \"keep-me\"\n\n{CONFIG_BEGIN}\n{expected}\n{CONFIG_END}\n\n[other]\nvalue = 7\n"
        );
        let (cleaned, managed) =
            cleaned_config_without_external_catalog(&original, &config).unwrap();
        assert!(managed);
        assert_eq!(cleaned, "model = \"keep-me\"\n\n\n[other]\nvalue = 7\n");
    }

    struct CatalogTempHome(std::path::PathBuf);

    impl CatalogTempHome {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "codex-selective-catalog-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for CatalogTempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn explicit_add_and_reset_preserve_user_config_and_its_backup() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let config_backup = atomic_file::backup_path(&config);
        let original = b"model = \"keep-me\"\n[other]\nvalue = 7\n";
        let user_backup = b"older user recovery point\n";
        std::fs::write(&config, original).unwrap();
        std::fs::write(&config_backup, user_backup).unwrap();
        let cancelled = AtomicBool::new(false);

        let added = add_tested_model_files(
            home.path(),
            "vendor/model-latest",
            Some("vendor"),
            &cancelled,
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap();
        assert_eq!(added.status, "applied_restart_pending");
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("model = \"keep-me\""));
        assert_eq!(std::fs::read(&config_backup).unwrap(), user_backup);
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            ["vendor/model-latest"]
        );
        add_tested_model_files(
            home.path(),
            "vendor/model-next",
            Some("vendor"),
            &cancelled,
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            ["vendor/model-latest", "vendor/model-next"]
        );

        // A prior config backup may still reference the manager catalog.
        let config_with_manager_block = std::fs::read(&config).unwrap();
        std::fs::write(&config_backup, &config_with_manager_block).unwrap();
        let reset = reset_owned_catalog_at(home.path(), || Ok(())).unwrap();
        assert_eq!(reset.status, "applied_restart_pending");
        let reset_config = std::fs::read_to_string(&config).unwrap();
        assert_eq!(
            toml::from_str::<toml::Value>(&reset_config).unwrap(),
            toml::from_str::<toml::Value>(std::str::from_utf8(original).unwrap()).unwrap()
        );
        assert!(!reset_config.contains("model_catalog_json"));
        assert_eq!(
            std::fs::read(&config_backup).unwrap(),
            config_with_manager_block
        );
        let detached_catalog = std::fs::read(catalog_path_for(home.path())).unwrap();
        assert!(owned_json_bytes(&detached_catalog, CATALOG_IDENTITY));
        assert!(
            catalog_model_ids(&serde_json::from_slice(&detached_catalog).unwrap())
                .unwrap()
                .is_empty()
        );
        let detached_state = read_catalog_state(home.path(), || Some(vec!["native-test".into()])).unwrap();
        assert_eq!(detached_state.status, "ok");
        assert_eq!(detached_state.model_ids, ["native-test"]);
        assert_eq!(detached_state.default_model.as_deref(), Some("keep-me"));

        let cancelled = AtomicBool::new(false);
        add_tested_model_files(
            home.path(),
            "vendor/fresh-model",
            Some("vendor"),
            &cancelled,
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            ["vendor/fresh-model"]
        );
    }

    #[test]
    fn first_add_seeds_native_models_and_each_later_add_only_appends() {
        let home = CatalogTempHome::new();
        let native = json!({
            "schema_version": 1,
            "fetched_at": "unix:1",
            "client_version": CATALOG_CLIENT_VERSION,
            "identity": CATALOG_IDENTITY,
            "models": [
                conservative_tested_model_entry("gpt-native-a", None, 1),
                conservative_tested_model_entry("gpt-native-b", None, 2),
            ]
        });
        let cancelled = AtomicBool::new(false);
        let add = |model_id: &str| {
            add_tested_model_files_with_validator(
                home.path(),
                model_id,
                Some("vendor"),
                &cancelled,
                || Ok(true),
                || Ok(native.clone()),
                |_| Ok(()),
                || {},
                || Ok(()),
            )
            .unwrap()
        };

        add("vendor/model-a");
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            ["gpt-native-a", "gpt-native-b", "vendor/model-a"]
        );
        add("vendor/model-b");
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            [
                "gpt-native-a",
                "gpt-native-b",
                "vendor/model-a",
                "vendor/model-b"
            ]
        );
    }

    #[test]
    fn first_add_preserves_native_token_truncation_policy_from_bundled_cli() {
        let home = CatalogTempHome::new();
        let mut native = fixture_native_catalog(&["gpt-6-astra"]);
        native["models"][0]["truncation_policy"] = json!({"mode":"tokens","limit":10000});
        let cancelled = AtomicBool::new(false);

        add_tested_model_files_with_validator(
            home.path(),
            "vendor/added-model",
            None,
            &cancelled,
            || Ok(true),
            || Ok(native),
            |_| Ok(()),
            || {},
            || Ok(()),
        )
        .unwrap();

        let catalog: Value =
            serde_json::from_slice(&std::fs::read(catalog_path_for(home.path())).unwrap()).unwrap();
        assert_eq!(catalog["models"][0]["slug"], "gpt-6-astra");
        assert_eq!(catalog["models"][0]["truncation_policy"]["mode"], "tokens");
        assert_eq!(
            catalog_model_ids(&catalog).unwrap(),
            ["gpt-6-astra", "vendor/added-model"]
        );
    }

    #[test]
    #[ignore = "driven by tools/test-single-model-add.py using its loopback gateway"]
    fn single_target_codex_acceptance() {
        let root = std::path::PathBuf::from(std::env::var_os("USB_PAIR_TEST_ROOT").unwrap());
        assert!(root.join("disposable-test-root").is_file());
        let home = root.join("codex");
        let model = "gemini-4-neon";
        if std::env::var("USB_PAIR_TEST_PHASE").unwrap() == "probe" {
            let port: u16 = std::env::var("USB_PAIR_TEST_PORT").unwrap().parse().unwrap();
            let client = crate::app::model_probe::ProbeClient::new(&format!("http://127.0.0.1:{port}/v1/"),
                "fixture-only", std::sync::Arc::new(AtomicBool::new(false)),
                std::time::Instant::now()+std::time::Duration::from_secs(15)).unwrap();
            tauri::async_runtime::block_on(client.quick_text_with_effort(model,"fixture","medium")).unwrap();
            assert_eq!(client.requests_started(), 1);
            let result = add_tested_model_files_with_validator(&home, model, None, &AtomicBool::new(false),
                || Ok(true), || Ok(empty_native_catalog()), |_| Ok(()), || {}, || Ok(())).unwrap();
            assert_eq!(result.status,"applied_restart_pending");
        } else {
            let state = catalog_state_for_home(&home).unwrap();
            assert!(state.model_ids.iter().any(|id| id == model));
            std::fs::write(root.join("reopened-codex.json"),serde_json::to_vec(&state).unwrap()).unwrap();
        }
    }

    #[test]
    fn add_after_reset_reseeds_native_models_and_does_not_restore_cleared_models() {
        let home = CatalogTempHome::new();
        let native = json!({
            "schema_version": 1,
            "fetched_at": "unix:1",
            "client_version": CATALOG_CLIENT_VERSION,
            "identity": CATALOG_IDENTITY,
            "models": [
                conservative_tested_model_entry("gpt-native-a", None, 1),
                conservative_tested_model_entry("gpt-native-b", None, 2),
            ]
        });
        let cancelled = AtomicBool::new(false);
        for id in ["vendor/old-a", "vendor/old-b"] {
            add_tested_model_files_with_validator(
                home.path(),
                id,
                Some("vendor"),
                &cancelled,
                || Ok(true),
                || Ok(native.clone()),
                |_| Ok(()),
                || {},
                || Ok(()),
            )
            .unwrap();
        }
        reset_owned_catalog_at(home.path(), || Ok(())).unwrap();
        add_tested_model_files_with_validator(
            home.path(),
            "vendor/new-after-reset",
            Some("vendor"),
            &cancelled,
            || Ok(true),
            || Ok(native),
            |_| Ok(()),
            || {},
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            ["gpt-native-a", "gpt-native-b", "vendor/new-after-reset"]
        );
    }

    #[test]
    fn missing_referenced_catalog_is_not_recreated_from_native_defaults() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = managed_catalog_config(home.path());
        std::fs::write(&config, &original).unwrap();
        let result = add_tested_model_files_with_validator(
            home.path(),
            "vendor/model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || panic!("must not silently recreate a referenced manager catalog"),
            |_| Ok(()),
            || {},
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!catalog_path_for(home.path()).exists());
    }

    #[test]
    fn empty_referenced_catalog_is_rejected_without_reseeding_or_writes() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let original_config = managed_catalog_config(home.path());
        let empty = serde_json::to_vec(&empty_native_catalog()).unwrap();
        std::fs::write(&config, &original_config).unwrap();
        std::fs::write(&catalog, &empty).unwrap();
        let result = add_tested_model_files_with_validator(
            home.path(),
            "vendor/model",
            None,
            &AtomicBool::new(false),
            || Ok(true),
            || panic!("an active empty manager catalog must not be reseeded"),
            |_| Ok(()),
            || {},
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&config).unwrap(), original_config);
        assert_eq!(std::fs::read(&catalog).unwrap(), empty);
    }

    #[test]
    fn cold_native_picker_uses_installed_version_and_preserves_manual_additions() {
        let home = CatalogTempHome::new();
        let dir = home.path();
        let config = config_path_for(dir);
        let original = "model = 'gpt-6-astra'\n";
        fs::write(&config, original).unwrap();
        let install = dir.join("app");
        fs::create_dir_all(install.join("resources")).unwrap();
        let ini = install.join("resources/owl-app.ini");
        let state = || catalog_state_for_install(dir, || Some(install.clone())).unwrap();
        for (version, count) in [("26.1111.21308", 9), ("26.1117.31558", 11),
                                 ("26.1117.41037", 11), ("26.1120.50957", 11)] {
            fs::write(&ini, format!("[Owl]\r\nAppVersion={version}\r\n")).unwrap();
            let first = state();
            assert_eq!(first.default_model.as_deref(), Some("gpt-6-astra"));
            assert_eq!(first.model_ids.len(), count);
            assert!(first.model_ids.iter().any(|id| id == "gpt-6.1-terra"));
            assert_eq!(first.model_ids.iter().any(|id| id == "gpt-6.2-astra"), count == 11);
            assert!(!first.model_ids.iter().any(|id| id == "gemini-4-neon" || id == "codex-auto-review"));
            assert_eq!(state(), first);
        }
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
        let picker = || NativeCatalogSource::new(dir, Some(install.clone())).picker_ids();
        assert!(set_model_default_for_install(dir, "gemini-4-neon", picker, || Ok(())).is_err());
        set_model_default_for_install(dir, "gpt-6.2-astra", picker, || Ok(())).unwrap();
        assert_eq!(state().default_model.as_deref(), Some("gpt-6.2-astra"));
        assert!(!catalog_path_for(dir).exists());
        fs::write(&ini, "AppVersion=26.9999.1").unwrap();
        assert!(picker().is_none());
        fs::write(&config, managed_catalog_config(dir)).unwrap();
        fs::write(catalog_path_for(dir), fixture_catalog("gemini-4-neon")).unwrap();
        let manual = catalog_state_for_install(dir, || panic!("managed catalog must not consult runtime")).unwrap();
        assert_eq!(manual.model_ids, ["gemini-4-neon"]);
    }

    #[test]
    #[ignore = "release QA compares against the actual bundled CLI debug models output"]
    fn native_picker_matches_installed_cli() {
        let root = PathBuf::from(std::env::var_os("USB_PICKER_QA_INSTALL").unwrap());
        let fixture: Value = serde_json::from_slice(&fs::read(std::env::var_os("USB_PICKER_QA_MODELS").unwrap()).unwrap()).unwrap();
        let home = CatalogTempHome::new();
        fs::write(config_path_for(home.path()), "model = 'gpt-6-astra'").unwrap();
        let source = NativeCatalogSource::new(home.path(), Some(root.clone()));
        let expected = visible_native_ids(&fixture);
        assert!(!expected.is_empty());
        assert_eq!(source.picker_ids().unwrap(), expected);
        let state = catalog_state_for_install(home.path(), || Some(root.clone())).unwrap();
        assert_eq!(state.model_ids, expected);
        if let Some(out) = std::env::var_os("USB_PICKER_QA_STATE") {
            fs::write(out, serde_json::to_vec(&state).unwrap()).unwrap();
        }
    }

    #[test]
    fn reopened_panel_recovers_native_membership_without_writing_config() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        std::fs::write(&config, "model = 'native-test'").unwrap();
        let first = catalog_state_for_home(home.path()).unwrap();
        assert_eq!(first.model_ids, ["native-test"]);
        assert_eq!(first.default_model.as_deref(), Some("native-test"));
        let cached = catalog_state_for_home(home.path()).unwrap();
        assert_eq!(first, cached);
        assert_eq!(std::fs::read_to_string(config).unwrap(), "model = 'native-test'");
    }

    #[test]
    fn catalog_state_ignores_unreferenced_owned_json() {
        let home = CatalogTempHome::new();
        let catalog = json!({
            "identity": CATALOG_IDENTITY,
            "models": [conservative_tested_model_entry("vendor/model", None, 1)]
        });
        std::fs::write(
            catalog_path_for(home.path()),
            serde_json::to_vec(&catalog).unwrap(),
        )
        .unwrap();

        let state = catalog_state_for_home(home.path()).unwrap();
        assert_eq!(state.status, "ok");
        assert!(state.model_ids.is_empty());
        assert!(state.message.contains("当前没有启用"));
    }

    #[test]
    fn add_never_replaces_detached_owned_catalog_when_existing_rows_are_invalid() {
        for stale_catalog in [
            json!({
                "identity": CATALOG_IDENTITY,
                "models": [
                    conservative_tested_model_entry("vendor/duplicate", None, 1),
                    conservative_tested_model_entry("vendor/duplicate", None, 2)
                ]
            }),
            json!({
                "identity": CATALOG_IDENTITY,
                "models": "malformed-but-owned"
            }),
        ] {
            let home = CatalogTempHome::new();
            std::fs::write(
                catalog_path_for(home.path()),
                serde_json::to_vec(&stale_catalog).unwrap(),
            )
            .unwrap();
            let original_config = std::fs::read(config_path_for(home.path())).ok();
            let cancelled = AtomicBool::new(false);
            let result = add_tested_model_files(
                home.path(),
                "vendor/fresh-model",
                Some("vendor"),
                &cancelled,
                || Ok(true),
                || {},
                || Ok(()),
            );
            assert!(result.is_err());
            assert_eq!(
                std::fs::read(catalog_path_for(home.path())).unwrap(),
                serde_json::to_vec(&stale_catalog).unwrap()
            );
            assert_eq!(
                std::fs::read(config_path_for(home.path())).ok(),
                original_config
            );
        }
    }

    #[test]
    fn add_appends_to_a_valid_detached_owned_catalog_instead_of_dropping_old_models() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let catalog = catalog_path_for(home.path());
        let previous = json!({
            "identity": CATALOG_IDENTITY,
            "models": [
                conservative_tested_model_entry("vendor/old-a", None, 1),
                conservative_tested_model_entry("vendor/old-b", None, 2),
            ]
        });
        std::fs::write(&catalog, serde_json::to_vec(&previous).unwrap()).unwrap();
        std::fs::write(&config, b"model = \"keep-me\"\n").unwrap();

        let added = add_tested_model_files(
            home.path(),
            "vendor/new-model",
            Some("vendor"),
            &AtomicBool::new(false),
            || Ok(true),
            || {},
            || Ok(()),
        )
        .unwrap();

        assert_eq!(added.status, "applied_restart_pending");
        assert_eq!(
            added.model_ids,
            ["vendor/old-a", "vendor/old-b", "vendor/new-model"]
        );
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            ["vendor/old-a", "vendor/old-b", "vendor/new-model"]
        );
    }

    #[test]
    fn add_and_reset_fail_closed_on_external_catalog_override_without_mutation() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = b"model = \"keep-me\"\nmodel_catalog_json = \"user-catalog.json\"\n";
        std::fs::write(&config, original).unwrap();
        let cancelled = AtomicBool::new(false);

        assert!(add_tested_model_files(
            home.path(),
            "vendor/model",
            None,
            &cancelled,
            || Ok(true),
            || {},
            || Ok(()),
        )
        .is_err());
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!catalog_path_for(home.path()).exists());

        let owned_catalog = json!({
            "identity": CATALOG_IDENTITY,
            "models": [conservative_tested_model_entry("vendor/model", None, 1)]
        });
        std::fs::write(
            catalog_path_for(home.path()),
            serde_json::to_vec(&owned_catalog).unwrap(),
        )
        .unwrap();
        assert!(reset_owned_catalog_at(home.path(), || Ok(())).is_err());
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(catalog_path_for(home.path()).exists());
    }

    #[test]
    fn cancelled_add_does_not_cross_the_catalog_commit_boundary() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = b"model = \"unchanged\"\n";
        std::fs::write(&config, original).unwrap();
        let cancelled = AtomicBool::new(true);
        let committed = AtomicBool::new(false);

        let result = add_tested_model_files(
            home.path(),
            "vendor/model",
            None,
            &cancelled,
            || Ok(true),
            || committed.store(true, AtomicOrdering::Release),
            || Ok(()),
        );
        assert!(result.is_err());
        assert!(!committed.load(AtomicOrdering::Acquire));
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!catalog_path_for(home.path()).exists());
    }

    #[test]
    fn cancellation_after_final_precommit_check_leaves_files_untouched() {
        use std::cell::Cell;

        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        let original = b"model = \"unchanged\"\n";
        std::fs::write(&config, original).unwrap();
        let cancelled = AtomicBool::new(false);
        let checks = Cell::new(0);
        let committed = AtomicBool::new(false);

        let result = add_tested_model_files(
            home.path(),
            "vendor/model",
            None,
            &cancelled,
            || {
                let count = checks.get() + 1;
                checks.set(count);
                if count == 2 {
                    cancelled.store(true, AtomicOrdering::Release);
                }
                Ok(true)
            },
            || committed.store(true, AtomicOrdering::Release),
            || Ok(()),
        );

        assert!(result.is_err());
        assert!(!committed.load(AtomicOrdering::Acquire));
        assert_eq!(std::fs::read(&config).unwrap(), original);
        assert!(!catalog_path_for(home.path()).exists());
    }

    #[test]
    fn cancellation_after_commit_boundary_keeps_applied_catalog_state() {
        let home = CatalogTempHome::new();
        let config = config_path_for(home.path());
        std::fs::write(&config, b"model = \"unchanged\"\n").unwrap();
        let cancelled = AtomicBool::new(false);

        let result = add_tested_model_files(
            home.path(),
            "vendor/model",
            None,
            &cancelled,
            || Ok(true),
            || cancelled.store(true, AtomicOrdering::Release),
            || Ok(()),
        )
        .unwrap();

        assert!(cancelled.load(AtomicOrdering::Acquire));
        assert_eq!(result.status, "applied_restart_pending");
        assert_eq!(result.model_ids, ["vendor/model"]);
        assert_eq!(
            catalog_state_for_home(home.path()).unwrap().model_ids,
            ["vendor/model"]
        );
    }

    #[tokio::test]
    async fn catalog_mutation_lock_serializes_add_before_queued_reset() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let held = lock.lock().await;
        let order = Arc::new(Mutex::new(Vec::new()));

        let (add_ready_tx, add_ready_rx) = tokio::sync::oneshot::channel();
        let add_lock = lock.clone();
        let add_order = order.clone();
        let add = tokio::spawn(async move {
            add_ready_tx.send(()).unwrap();
            with_catalog_mutation_lock(&add_lock, async {
                add_order.lock().unwrap().push("add");
                tokio::task::yield_now().await;
            })
            .await;
        });
        add_ready_rx.await.unwrap();

        let (reset_ready_tx, reset_ready_rx) = tokio::sync::oneshot::channel();
        let reset_lock = lock.clone();
        let reset_order = order.clone();
        let reset = tokio::spawn(async move {
            reset_ready_tx.send(()).unwrap();
            with_catalog_mutation_lock(&reset_lock, async {
                reset_order.lock().unwrap().push("reset");
            })
            .await;
        });
        reset_ready_rx.await.unwrap();
        drop(held);

        add.await.unwrap();
        reset.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["add", "reset"]);
    }

    #[tokio::test]
    async fn catalog_mutation_lock_reset_first_rejects_queued_add_without_writes() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let held = lock.lock().await;
        let reset_finished = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicBool::new(false));
        let order = Arc::new(Mutex::new(Vec::new()));

        let (reset_ready_tx, reset_ready_rx) = tokio::sync::oneshot::channel();
        let reset_lock = lock.clone();
        let reset_done = reset_finished.clone();
        let reset_order = order.clone();
        let reset = tokio::spawn(async move {
            reset_ready_tx.send(()).unwrap();
            with_catalog_mutation_lock(&reset_lock, async {
                reset_order.lock().unwrap().push("reset");
                reset_done.store(true, AtomicOrdering::Release);
            })
            .await;
        });
        reset_ready_rx.await.unwrap();

        let (add_ready_tx, add_ready_rx) = tokio::sync::oneshot::channel();
        let add_lock = lock.clone();
        let add_reset_done = reset_finished.clone();
        let add_writes = writes.clone();
        let add_order = order.clone();
        let add = tokio::spawn(async move {
            add_ready_tx.send(()).unwrap();
            with_catalog_mutation_lock(&add_lock, async {
                if add_reset_done.load(AtomicOrdering::Acquire) {
                    add_order.lock().unwrap().push("add-rejected");
                } else {
                    add_writes.store(true, AtomicOrdering::Release);
                    add_order.lock().unwrap().push("add-write");
                }
            })
            .await;
        });
        add_ready_rx.await.unwrap();
        drop(held);

        reset.await.unwrap();
        add.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["reset", "add-rejected"]);
        assert!(!writes.load(AtomicOrdering::Acquire));
    }

    #[test]
    fn generation_probes_are_limited_to_server_certified_models() {
        let certified = vec!["glm-5.2".into(), "deepseek-v4-flash".into()];
        assert!(!should_probe_gateway_model(false, &certified, "glm-5.2"));
        assert!(!should_probe_gateway_model(
            true,
            &certified,
            "unverified-model"
        ));
        assert!(should_probe_gateway_model(true, &certified, "glm-5.2"));
        assert!(should_probe_gateway_model(
            true,
            &certified,
            "deepseek-v4-flash"
        ));
    }

    #[test]
    fn complete_setup_proof_is_confirmed_only_after_checkpoint_write() {
        use std::cell::Cell;
        use std::cell::RefCell;

        let bytes = br#"{"autoSetup":{"phase":"complete"}}"#;
        let persisted = RefCell::new(Some(b"inflight-checkpoint".to_vec()));
        let confirmed = Cell::new(false);
        commit_completed_auto_setup_checkpoint(
            &Some(b"inflight-checkpoint".to_vec()),
            bytes,
            || Ok(persisted.borrow().clone()),
            |written_bytes| {
                assert_eq!(written_bytes, bytes);
                *persisted.borrow_mut() = Some(written_bytes.to_vec());
                Ok(())
            },
            || {
                assert_eq!(persisted.borrow().as_deref(), Some(bytes.as_slice()));
                confirmed.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(confirmed.get());

        let confirmed_after_failed_write = Cell::new(false);
        let failed = commit_completed_auto_setup_checkpoint(
            &Some(b"inflight-checkpoint".to_vec()),
            bytes,
            || Ok(Some(b"inflight-checkpoint".to_vec())),
            |_| Err(engine("injected checkpoint write failure")),
            || {
                confirmed_after_failed_write.set(true);
                Ok(())
            },
        );
        assert!(failed.is_err());
        assert!(!confirmed_after_failed_write.get());

        let confirmed_after_oversized_checkpoint = Cell::new(false);
        let oversized = vec![0; BODY_LIMIT + 1];
        assert!(commit_completed_auto_setup_checkpoint(
            &Some(b"inflight-checkpoint".to_vec()),
            &oversized,
            || panic!("oversized checkpoint must not read or write"),
            |_| panic!("oversized checkpoint must not be written"),
            || {
                confirmed_after_oversized_checkpoint.set(true);
                Ok(())
            },
        )
        .is_err());
        assert!(!confirmed_after_oversized_checkpoint.get());

        let wrote_conflict = Cell::new(false);
        let confirmed_after_conflict = Cell::new(false);
        let conflict = commit_completed_auto_setup_checkpoint(
            &Some(b"inflight-checkpoint".to_vec()),
            bytes,
            || Ok(Some(b"externally-modified".to_vec())),
            |_| {
                wrote_conflict.set(true);
                Ok(())
            },
            || {
                confirmed_after_conflict.set(true);
                Ok(())
            },
        );
        assert!(conflict.is_err());
        assert!(!wrote_conflict.get());
        assert!(!confirmed_after_conflict.get());

        let readback_count = Cell::new(0);
        let confirmed_after_bad_readback = Cell::new(false);
        let bad_readback = commit_completed_auto_setup_checkpoint(
            &Some(b"inflight-checkpoint".to_vec()),
            bytes,
            || {
                let count = readback_count.get() + 1;
                readback_count.set(count);
                Ok(Some(if count == 1 {
                    b"inflight-checkpoint".to_vec()
                } else {
                    b"external-rewrite".to_vec()
                }))
            },
            |_| Ok(()),
            || {
                confirmed_after_bad_readback.set(true);
                Ok(())
            },
        );
        assert!(bad_readback.is_err());
        assert_eq!(readback_count.get(), 2);
        assert!(!confirmed_after_bad_readback.get());
    }

    #[test]
    fn publish_completion_requires_applied_native_candidate_and_complete_checkpoint_readback() {
        use std::cell::{Cell, RefCell};

        let mut checkpoint = checkpoint_fixture();
        checkpoint.phase = AutoSetupPhase::ApplyPending;
        checkpoint.candidates[0].status = AutoSetupCandidateStatus::NativeComplete;
        checkpoint.candidates[0].result_code = Some("native-complete".into());
        let context = CapabilityContext {
            binding_fingerprint: "fixture-binding".into(),
            codex_version: Some("fixture-codex".into()),
            native_runtime_version: Some("fixture-runtime".into()),
            adapter_version: Some("fixture-adapter".into()),
        };
        let models = vec![ModelCapabilityReport::discovered(
            "glm-5.2".into(),
            Some("zhipu".into()),
        )];
        let expected_bytes = b"apply-pending-checkpoint".to_vec();
        let mut expected = Some(expected_bytes.clone());
        let persisted = RefCell::new(Some(expected_bytes.clone()));
        let confirmed = Cell::new(false);

        complete_auto_setup_after_apply(
            true,
            Some(&mut checkpoint),
            Some("glm-5.2"),
            &context,
            1_790_352_001,
            &models,
            &mut expected,
            || Ok(persisted.borrow().clone()),
            |bytes| {
                let sidecar: Value = serde_json::from_slice(bytes).unwrap();
                assert_eq!(sidecar["autoSetup"]["phase"], "complete");
                assert_eq!(
                    sidecar["autoSetup"]["candidates"][0]["resultCode"],
                    "apply-complete"
                );
                *persisted.borrow_mut() = Some(bytes.to_vec());
                Ok(())
            },
            || {
                let sidecar: Value = serde_json::from_slice(
                    persisted
                        .borrow()
                        .as_deref()
                        .expect("complete sidecar must be persisted"),
                )
                .unwrap();
                assert_eq!(sidecar["autoSetup"]["phase"], "complete");
                confirmed.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(confirmed.get());
        assert_eq!(checkpoint.phase, AutoSetupPhase::Complete);
        assert_eq!(expected, *persisted.borrow());

        let mut not_applied = checkpoint_fixture();
        let mut not_applied_expected = Some(expected_bytes.clone());
        let wrote_when_not_applied = Cell::new(false);
        let confirmed_when_not_applied = Cell::new(false);
        complete_auto_setup_after_apply(
            false,
            Some(&mut not_applied),
            None,
            &context,
            1_790_352_001,
            &models,
            &mut not_applied_expected,
            || panic!("an unapplied result must not inspect a completion checkpoint"),
            |_| {
                wrote_when_not_applied.set(true);
                Ok(())
            },
            || {
                confirmed_when_not_applied.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(not_applied.phase, AutoSetupPhase::GatewayVerification);
        assert!(!wrote_when_not_applied.get());
        assert!(!confirmed_when_not_applied.get());

        let mut missing_candidate = checkpoint_fixture();
        missing_candidate.phase = AutoSetupPhase::ApplyPending;
        missing_candidate.candidates[0].status = AutoSetupCandidateStatus::NativeComplete;
        let missing_result = complete_auto_setup_after_apply(
            true,
            Some(&mut missing_candidate),
            Some("unlisted-model"),
            &context,
            1_790_352_001,
            &models,
            &mut not_applied_expected,
            || panic!("a missing candidate must fail before checkpoint I/O"),
            |_| panic!("a missing candidate must not be written"),
            || panic!("a missing candidate must not confirm activation"),
        );
        assert!(missing_result.is_err());
        assert_eq!(missing_candidate.phase, AutoSetupPhase::ApplyPending);

        let missing_checkpoint = complete_auto_setup_after_apply(
            true,
            None,
            Some("glm-5.2"),
            &context,
            1_790_352_001,
            &models,
            &mut not_applied_expected,
            || panic!("a missing checkpoint must fail before I/O"),
            |_| panic!("a missing checkpoint must not be written"),
            || panic!("a missing checkpoint must not confirm activation"),
        );
        assert!(missing_checkpoint.is_err());

        let mut proof_rejected = checkpoint_fixture();
        proof_rejected.phase = AutoSetupPhase::ApplyPending;
        proof_rejected.candidates[0].status = AutoSetupCandidateStatus::NativeComplete;
        let mut proof_rejected_expected = Some(expected_bytes.clone());
        let proof_rejected_persisted = RefCell::new(Some(expected_bytes));
        let proof_rejected_result = complete_auto_setup_after_apply(
            true,
            Some(&mut proof_rejected),
            Some("glm-5.2"),
            &context,
            1_790_352_001,
            &models,
            &mut proof_rejected_expected,
            || Ok(proof_rejected_persisted.borrow().clone()),
            |bytes| {
                *proof_rejected_persisted.borrow_mut() = Some(bytes.to_vec());
                Ok(())
            },
            || Err("synthetic-live-proof-drift"),
        );
        assert!(proof_rejected_result.is_err());
        assert_eq!(
            proof_rejected_expected.as_deref(),
            Some(b"apply-pending-checkpoint".as_slice())
        );
        let persisted_sidecar: Value =
            serde_json::from_slice(proof_rejected_persisted.borrow().as_deref().unwrap()).unwrap();
        assert_eq!(persisted_sidecar["autoSetup"]["phase"], "complete");
    }

    fn checkpoint_fixture() -> AutoSetupCheckpoint {
        AutoSetupCheckpoint {
            operation_id: "operation-fixture-1".into(),
            phase: AutoSetupPhase::GatewayVerification,
            service_revision: "c4d48cf753c62f166d848c06c1fc25a23430316d".into(),
            authorization_scope_sha256: "a".repeat(64),
            started_at_utc: "2026-09-26T00:00:00Z".into(),
            deadline_utc: "2026-09-26T00:32:00Z".into(),
            monotonic_clock_source: AUTO_SETUP_CLOCK_SOURCE.into(),
            boot_identity_source: AUTO_SETUP_BOOT_SOURCE.into(),
            boot_identity: "2026-09-25T12:00:00.0000000Z".into(),
            started_monotonic_ms: 1_000,
            deadline_monotonic_ms: 1_000 + activation::AUTO_SETUP_BUDGET.as_millis() as u64,
            candidates: ["glm-5.2", "deepseek-v4-flash", "claude-fable-5"]
                .into_iter()
                .enumerate()
                .map(|(index, model_id)| AutoSetupCandidate {
                    model_id: model_id.into(),
                    status: if index == 0 {
                        AutoSetupCandidateStatus::Inflight
                    } else {
                        AutoSetupCandidateStatus::Untouched
                    },
                    result_code: if index == 0 {
                        Some("probe-inflight".into())
                    } else {
                        None
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn resume_checkpoint_keeps_only_untouched_candidates_and_never_imports_old_results() {
        let mut checkpoint = checkpoint_fixture();
        let now = SetupClock {
            boot_identity: checkpoint.boot_identity.clone(),
            monotonic_ms: 2_000,
            utc_now: "2026-09-26T00:00:01Z".into(),
            unix_now: 1_790_352_001,
        };
        let candidates = checkpoint
            .candidates
            .iter()
            .map(|candidate| candidate.model_id.clone())
            .collect::<Vec<_>>();
        assert!(valid_auto_setup_checkpoint_shape(&checkpoint));
        assert!(auto_setup_checkpoint_matches_resume(
            &checkpoint,
            &now,
            &checkpoint.service_revision,
            &checkpoint.authorization_scope_sha256,
            &candidates,
        ));
        mark_prior_candidate_results_untrusted(&mut checkpoint);
        assert_eq!(
            checkpoint.candidates[0].status,
            AutoSetupCandidateStatus::Uncertain
        );
        assert_eq!(
            checkpoint.candidates[0].result_code.as_deref(),
            Some("previous-process-result-untrusted")
        );
        assert!(checkpoint.candidates[1..]
            .iter()
            .all(|candidate| candidate.status == AutoSetupCandidateStatus::Untouched));
        assert!(has_untouched_auto_candidates(&checkpoint));
        let serialized = serde_json::to_string(&checkpoint).unwrap();
        assert!(!serialized.contains("device_api_key"));
        assert!(!serialized.contains("request_body"));
    }

    #[test]
    fn checkpoint_resume_rejects_boot_deadline_revision_scope_and_apply_mismatches() {
        let checkpoint = checkpoint_fixture();
        let now = SetupClock {
            boot_identity: checkpoint.boot_identity.clone(),
            monotonic_ms: 2_000,
            utc_now: "2026-09-26T00:00:01Z".into(),
            unix_now: 1_790_352_001,
        };
        let candidates = checkpoint
            .candidates
            .iter()
            .map(|candidate| candidate.model_id.clone())
            .collect::<Vec<_>>();
        assert!(!auto_setup_checkpoint_matches_resume(
            &checkpoint,
            &SetupClock {
                boot_identity: "2026-09-24T00:00:00Z".into(),
                ..now.clone()
            },
            &checkpoint.service_revision,
            &checkpoint.authorization_scope_sha256,
            &candidates,
        ));
        assert!(!auto_setup_checkpoint_matches_resume(
            &checkpoint,
            &SetupClock {
                monotonic_ms: checkpoint.deadline_monotonic_ms,
                ..now.clone()
            },
            &checkpoint.service_revision,
            &checkpoint.authorization_scope_sha256,
            &candidates,
        ));
        assert!(!auto_setup_checkpoint_matches_resume(
            &checkpoint,
            &now,
            "0000000000000000000000000000000000000000",
            &checkpoint.authorization_scope_sha256,
            &candidates,
        ));
        assert!(!auto_setup_checkpoint_matches_resume(
            &checkpoint,
            &now,
            &checkpoint.service_revision,
            &"b".repeat(64),
            &candidates,
        ));
        let mut applying = checkpoint.clone();
        applying.phase = AutoSetupPhase::ApplyPending;
        assert!(!auto_setup_checkpoint_matches_resume(
            &applying,
            &now,
            &applying.service_revision,
            &applying.authorization_scope_sha256,
            &candidates,
        ));
    }

    #[test]
    fn malformed_checkpoint_fields_are_rejected() {
        let mut checkpoint = checkpoint_fixture();
        checkpoint.deadline_monotonic_ms += 1;
        assert!(!valid_auto_setup_checkpoint_shape(&checkpoint));
        checkpoint = checkpoint_fixture();
        checkpoint.candidates[1].model_id = checkpoint.candidates[0].model_id.clone();
        assert!(!valid_auto_setup_checkpoint_shape(&checkpoint));
        checkpoint = checkpoint_fixture();
        checkpoint.candidates[0].result_code = Some("secret-key-value".into());
        assert!(!valid_auto_setup_checkpoint_shape(&checkpoint));
    }

    fn compatibility_fixture() -> (Value, Value) {
        let models = ["glm-5.2", "deepseek-v4-flash", "claude-fable-5"];
        let capabilities = REQUIRED_CODEX_CAPABILITIES;
        let manifest_models = models.iter().map(|model| json!({
            "id": model,
            "certification_id": format!("{CODEX_CERTIFICATION_PREFIX}{model}-sha256-{CODEX_CERTIFICATION_EVIDENCE_SHA256}"),
            "capabilities": capabilities,
        })).collect::<Vec<_>>();
        let manifest = json!({
            "schema_version": 1,
            "service_revision": "c4d48cf753c62f166d848c06c1fc25a23430316d",
            "profile_id": CODEX_COMPATIBILITY_PROFILE,
            "evidence_recorded_at": "2026-09-25T17:50:06Z",
            "evidence_time_source": CODEX_EVIDENCE_TIME_SOURCE,
            "model_priority": models,
            "default_model_id": models[0],
            "models": manifest_models,
        });
        let catalog = json!({ "object": "list", "data": [
            {"id":"claude-fable-5"}, {"id":"unverified-model"},
            {"id":"deepseek-v4-flash"}, {"id":"glm-5.2"}
        ]});
        (manifest, catalog)
    }

    #[test]
    fn compatibility_manifest_is_strict_and_intersected_with_exact_current_ids() {
        let (manifest, catalog) = compatibility_fixture();
        let accepted = validate_compatibility_manifest(&manifest, &catalog, "fixture-key")
            .expect("the matching certified model list should be accepted");
        assert_eq!(accepted.default_model_id, "glm-5.2");
        assert_eq!(
            accepted.model_priority,
            ["glm-5.2", "deepseek-v4-flash", "claude-fable-5"]
        );

        let filtered_catalog = json!({"data":[{"id":"glm-5.2"},{"id":"claude-fable-5"}]});
        let filtered = validate_compatibility_manifest(&manifest, &filtered_catalog, "fixture-key")
            .expect("lower priority IDs may be filtered by the local catalog");
        assert_eq!(filtered.model_priority, ["glm-5.2", "claude-fable-5"]);

        let no_default = json!({"data":[{"id":"deepseek-v4-flash"}]});
        assert_eq!(
            validate_compatibility_manifest(&manifest, &no_default, "fixture-key"),
            Err("certified-models-catalog-mismatch")
        );
    }

    #[test]
    fn compatibility_manifest_rejects_invalid_revision_priority_fields_and_certification() {
        let (valid, catalog) = compatibility_fixture();
        let cases = [
            {
                let mut value = valid.clone();
                value["service_revision"] = json!("unknown");
                value
            },
            {
                let mut value = valid.clone();
                value["default_model_id"] = json!("deepseek-v4-flash");
                value
            },
            {
                let mut value = valid.clone();
                value["models"][0]["certification_id"] = json!("untrusted");
                value
            },
            {
                let mut value = valid.clone();
                value["models"][0]["capabilities"] = json!(["responses"]);
                value
            },
            {
                let mut value = valid.clone();
                value["unexpected"] = json!(true);
                value
            },
            {
                let mut value = valid.clone();
                value["evidence_recorded_at"] = json!("2026-02-30T17:50:06Z");
                value
            },
        ];
        for invalid in cases {
            assert_eq!(
                validate_compatibility_manifest(&invalid, &catalog, "fixture-key"),
                Err("compatibility-manifest-invalid")
            );
        }
    }
    #[test]
    fn post_acknowledgement_failure_never_claims_no_application() {
        let mut result = report("fixture", "partial", "fixture");
        assert_eq!(activation_failure_status(&result), "incomplete");
        result.activation_status = "outcome_unconfirmed".into();
        assert_eq!(activation_failure_status(&result), "outcome_unconfirmed");
        result.default_model = Some("verified-fixture-model".into());
        assert_eq!(
            activation_failure_status(&result),
            "applied_restart_pending"
        );
    }

    #[test]
    fn discovery_does_not_grant_native_capabilities_or_read_extra_fields() {
        let payload = json!({"data":[{"id":"vendor/arbitrary","owned_by":"vendor","api_key":"fixture-only"}]});
        let models = normalize_models(parse_gateway_models(&payload));
        let model =
            ModelCapabilityReport::discovered(models[0].raw_id.clone(), models[0].owned_by.clone());
        assert_eq!(model.state, ModelState::Unverified);
        let encoded = serde_json::to_string(&model).unwrap();
        assert!(!encoded.contains("fixture-only"));
        assert!(!encoded.contains("unified_exec"));
        assert!(!encoded.contains("128000"));
        assert!(!encoded.contains("responses_lite"));
    }
    #[test]
    fn alias_normalization_preserves_vendor_and_raw_request_id() {
        let models = normalize_models(parse_gateway_models(&json!({"data":[
            {"id":"model-latest","owned_by":"a"},{"id":"model","owned_by":"a"},
            {"id":"model","owned_by":"b"},{"id":"rare-20260901","owned_by":"c"}]})));
        assert_eq!(models.len(), 3);
        assert!(models.iter().any(|m| m.raw_id == "rare-20260901"));
        assert_eq!(parse_date_suffix("2026-02-29"), None);
        assert_eq!(parse_date_suffix("2024-02-29"), Some(20240229));
    }
    #[test]
    fn managed_removal_preserves_user_settings_and_rejects_corruption() {
        let text = format!(
            "model = \"user-selected\"\r\n{CONFIG_BEGIN}\r\nmodel_catalog_json = \"owned.json\"\r\n{CONFIG_END}\r\n[other]\r\nx = 1\r\n"
        );
        assert_eq!(
            remove_managed_config(&text).unwrap(),
            "model = \"user-selected\"\r\n[other]\r\nx = 1\r\n"
        );
        assert!(remove_managed_config(&format!(
            "{CONFIG_BEGIN}\nmodel = \"user\"\n{CONFIG_END}\n"
        ))
        .is_err());
        assert!(remove_managed_config(&format!("{CONFIG_BEGIN}\n")).is_err());
        assert!(remove_managed_config(&format!("{CONFIG_END}\n")).is_err());
        assert!(remove_managed_config(&format!(
            "{CONFIG_BEGIN}\n{CONFIG_END}\n{CONFIG_BEGIN}\n{CONFIG_END}\n"
        ))
        .is_err());
    }
    fn run_registry() -> RunRegistry {
        RunRegistry {
            active: None,
            cancelled_before_start: BTreeSet::new(),
            finished: VecDeque::new(),
        }
    }
    #[test]
    fn cancellation_before_start_is_retained_and_never_runs() {
        let mut registry = run_registry();
        assert!(registry.cancel("early"));
        assert!(registry.cancel("early"));
        assert_eq!(
            registry.begin("early").unwrap_err(),
            RunAdmission::Cancelled
        );
        assert!(!registry.cancel("early"));
        assert_eq!(registry.begin("early").unwrap_err(), RunAdmission::Finished);
    }
    #[test]
    fn cancellation_only_marks_its_own_active_run_and_cannot_undo_commit() {
        let mut registry = run_registry();
        let flag = registry.begin("owner").unwrap();
        assert!(registry.cancel("other"));
        assert!(!flag.load(AtomicOrdering::Acquire));
        assert!(registry.cancel("owner"));
        assert!(flag.load(AtomicOrdering::Acquire));
        registry.finish("owner");
        assert!(!registry.cancel("owner"));
        assert_eq!(
            registry.begin("other").unwrap_err(),
            RunAdmission::Cancelled
        );
    }
    #[test]
    fn full_cancellation_registry_does_not_silently_drop_an_acknowledgement() {
        let mut registry = run_registry();
        for index in 0..RUN_HISTORY_LIMIT {
            assert!(registry.cancel(&format!("pending-{index}")));
        }
        assert!(!registry.cancel("overflow"));
        assert_eq!(registry.begin("new").unwrap_err(), RunAdmission::Busy);
        assert_eq!(
            registry.begin("pending-0").unwrap_err(),
            RunAdmission::Cancelled
        );
        assert!(registry.begin("new").is_ok());
        assert_eq!(registry.cancelled_before_start.len(), RUN_HISTORY_LIMIT - 1);
    }
    #[test]
    fn completed_history_is_bounded_and_request_ids_are_validated() {
        let mut registry = run_registry();
        for index in 0..RUN_HISTORY_LIMIT + 10 {
            let id = format!("run-{index}");
            registry.begin(&id).unwrap();
            registry.finish(&id);
        }
        assert_eq!(registry.finished.len(), RUN_HISTORY_LIMIT);
        assert!(valid_run_id("probe-abc_123"));
        for invalid in ["", "bad\nrequest", "bad/request"] {
            assert!(!valid_run_id(invalid));
        }
        assert!(!valid_run_id(&"a".repeat(65)));
    }
}

#[cfg(test)]
#[path = "model_catalog_storage_tests.rs"]
mod storage_tests;
