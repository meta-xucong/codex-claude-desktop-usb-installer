//! Uninstall the desktop image staged by this product and its matching Code cache.
use super::uninstall_cleanup::{disconnect_usb_claude, pin_readonly_path, remove_empty_directory, remove_managed_version, remove_tree_no_follow};
use super::claude_desktop::models::PROFILE;
use crate::errors::AppError;
use serde::Deserialize;
use std::{fs, io, os::windows::process::CommandExt, path::{Path, PathBuf}, process::Command};

#[derive(Deserialize)]
struct Release { desktop: String, code: String, archive: String }

fn version(value: &str, count: usize) -> bool {
    value.split('.').count() == count && value.split('.').all(|n|
        !n.is_empty() && n.len() <= 5 && n.parse::<u16>().is_ok_and(|v| v.to_string() == n))
}

// Read profile registration only for an explicit uninstall. Never modify another profile.
// A profile we cannot inspect may still depend on the shared desktop.
const PROFILE_SCOPE: &str = r#"
$ErrorActionPreference='Stop'
$programs=[Environment]::GetFolderPath('ProgramFiles')
$other=$false
try {
  foreach ($item in (Get-ChildItem -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList')) {
    if ($item.PSChildName -match '^S-1-5-(18|19|20)$') {continue}
    $profile=[Environment]::ExpandEnvironmentVariables([string]$item.GetValue('ProfileImagePath'))
    if (!$profile -or ![IO.Path]::IsPathRooted($profile)) {$other=$true;break}
    if ([IO.Path]::GetFullPath($profile).TrimEnd('\') -ieq $env:CAM_UNINSTALL_USER.TrimEnd('\')) {continue}
    $local=Join-Path $profile 'AppData\Local'
    $hive='Registry::HKEY_USERS\'+$item.PSChildName+'\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders'
    if (Test-Path -LiteralPath $hive) {
      $override=(Get-Item -LiteralPath $hive).GetValue('Local AppData',$null,'DoNotExpandEnvironmentNames')
      if ($override) {
        $override=([string]$override).Replace('%USERPROFILE%',$profile)
        if ($override.Contains('%') -or ![IO.Path]::IsPathRooted($override)) {$other=$true;break}
        $local=$override
      }
    } elseif (Test-Path -LiteralPath (Join-Path $profile 'NTUSER.DAT')) {
      # Unloaded profiles may redirect Local AppData. Keep the shared image.
      $other=$true;break
    }
    $managed=Join-Path $local 'CodexAppManager\claude-desktop'
    if ((Test-Path -LiteralPath (Join-Path $managed 'desktop-version')) -or
        (Test-Path -LiteralPath (Join-Path $managed 'connection.json')) -or
        (Test-Path -LiteralPath (Join-Path $managed 'desktop-pending.json'))) {$other=$true;break}
  }
} catch {$other=$true}
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
@{programs=$programs;other=$other}|ConvertTo-Json -Compress
"#;

#[derive(Deserialize)]
struct Scope { programs: PathBuf, other: bool }

pub(crate) fn run(notes: &mut Vec<String>) -> Result<(), AppError> {
    let paths = super::usb_guard::local_data_paths()?;
    let user = paths.user_profile.ok_or_else(|| AppError::Engine("无法定位当前桌面用户。".into()))?;
    let output = Command::new(super::runtime::windows_powershell()?)
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", PROFILE_SCOPE])
        .env("CAM_UNINSTALL_USER", user).creation_flags(0x08000000).output()
        .map_err(|e| AppError::Engine(format!("读取 Claude 卸载范围失败：{e}")))?;
    let scope: Scope = serde_json::from_slice(&output.stdout)
        .map_err(|_| AppError::Engine("无法确定受管 Claude 桌面部署位置。".into()))?;
    if !output.status.success() || !scope.programs.is_absolute() {
        return Err(AppError::Engine("无法确定受管 Claude 桌面部署位置。".into()));
    }
    remove(&scope.programs.join("CodexUsbClaudeDesktop"), &paths.local_app_data, &paths.roaming_app_data, scope.other, notes)
        .map_err(AppError::Engine)
}

fn entries(path: &Path) -> Result<Vec<fs::DirEntry>, String> {
    match fs::read_dir(path) {
        Ok(entries) => entries.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("无法检查 Claude 目录 {}：{e}", path.display())),
    }
}

fn detach_profile(data: &Path, base: &Path) -> Result<(), String> {
    use serde_json::Value;
    let library = data.join("Claude-3p/configLibrary");
    let profile = library.join(format!("{PROFILE}.json"));
    if !profile.try_exists().map_err(|e| e.to_string())? { return Ok(()); }
    let json = |raw: &[u8]| serde_json::from_slice::<Value>(
        raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)).map_err(|e| e.to_string());
    super::uninstall_cleanup::remove_binding_file_if(&profile, |raw| {
        let config = json(raw)?;
        let Some(helper) = config["inferenceCredentialHelper"].as_str() else { return Ok(false) };
        let helper = helper.replace('/', "\\");
        let ours = ["Get-UsbClaudeCredential.exe", "Get-UsbClaudeCredential.ps1"].iter().any(|name| {
            let expected = base.join(name).to_string_lossy().replace('/', "\\");
            helper.trim_start_matches(r"\\?\").eq_ignore_ascii_case(expected.trim_start_matches(r"\\?\"))
        });
        if !ours || config["inferenceProvider"] != "gateway"
            || !config["inferenceGatewayBaseUrl"].as_str().is_some_and(super::claude_desktop::model_relay::is_managed_gateway)
            || !(config["inferenceGatewayApiKey"].is_null() || config["inferenceGatewayApiKey"] == "") {
            return Ok(false);
        }

        let index = library.join("_meta.json");
        if !index.try_exists().map_err(|e| e.to_string())? { return Ok(true); }
        let mut meta = {
            let _pin = pin_readonly_path(&index)?;
            json(&fs::read(&index).map_err(|e| e.to_string())?)?
        };
        let obj = meta.as_object_mut().ok_or("Claude 配置索引格式不正确")?;
        let mut changed = obj.get("appliedId").and_then(Value::as_str) == Some(PROFILE);
        if changed { obj.remove("appliedId"); }
        if let Some(entries) = obj.get_mut("entries") {
            let rows = entries.as_array_mut().ok_or("Claude 配置索引 entries 格式不正确")?;
            let before = rows.len();
            rows.retain(|r| r["id"].as_str() != Some(PROFILE));
            changed |= before != rows.len();
        }
        if changed {
            if obj.keys().all(|key| key == "entries") &&
                obj.get("entries").and_then(Value::as_array).is_none_or(Vec::is_empty) {
                fs::remove_file(&index).map_err(|e| e.to_string())?;
            } else {
                let bytes = serde_json::to_vec_pretty(&meta).map_err(|e| e.to_string())?;
                super::atomic_file::write_atomic_preserving_backup(&index, &bytes).map_err(|e| e.to_string())?;
            }
        }
        Ok(true)
    }).map_err(|e| format!("解除 Claude 受管配置失败：{e}"))
}

fn remove(machine: &Path, local: &Path, roaming: &Path, shared: bool, notes: &mut Vec<String>) -> Result<(), String> {
    let base = local.join("CodexAppManager/claude-desktop");
    let external_desktop = local.join("AnthropicClaude").is_dir()
        || local.join("Programs/Claude").is_dir()
        || local.join("Microsoft/WindowsApps/claude-desktop.exe").symlink_metadata().is_ok();
    let mut images = Vec::new();
    for item in entries(machine)? {
        let name = item.file_name().to_string_lossy().into_owned();
        if !version(&name, 4) || !item.file_type().map_err(|e| e.to_string())?.is_dir() { continue; }
        let folder = item.path();
        let receipt = folder.join("release.json");
        if !receipt.try_exists().map_err(|e| e.to_string())? {
            // A crash can occur just after the last file is removed.
            if !shared && entries(&folder)?.is_empty() {
                remove_empty_directory(&folder)?;
            } else if !shared {
                return Err(format!("Claude 版本目录缺少部署记录，已保留：{name}"));
            }
            continue;
        }
        let pair: Release = {
            let _pin = pin_readonly_path(&receipt)?;
            serde_json::from_slice(&fs::read(&receipt).map_err(|e| e.to_string())?)
                .map_err(|_| format!("无法读取 Claude {name} 的部署记录"))?
        };
        if pair.desktop != name || !version(&pair.code, 3) || pair.archive.len() != 64
            || !pair.archive.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("Claude {name} 部署记录与目录不匹配"));
        }
        let mut code = local.join("Claude-3p/claude-code").join(pair.code);
        if name != "1.4758.0.0" { code.push(&pair.archive[..12]); }
        if !external_desktop && base.is_dir() {
            remove_tree_no_follow(&code).map_err(|e| format!("清理本机 Claude Code 运行时失败：{e}"))?;
        }
        images.push(folder);
    }
    if shared && !images.is_empty() {
        notes.push("共享 Claude 桌面已保留，供其他 Windows 用户使用。".into());
    } else {
        for image in images {
            remove_managed_version(&image).map_err(|e| format!("清理受管 Claude 桌面失败：{e}"))?;
        }
        if machine.try_exists().map_err(|e| e.to_string())? && entries(machine)?.is_empty() {
            remove_empty_directory(machine)?;
        }
    }
    if external_desktop {
        notes.push("检测到独立安装的 Claude，已保留其共用的 Code 运行时。".into());
    }
    for data in [local, roaming] { detach_profile(data, &base)?; }
    disconnect_usb_claude(local)?;
    // User models and skills can also be used by a separately installed Claude.
    // Keep their ownership records alongside those preferences so a reinstall
    // can still update them. The ready marker was removed by disconnect above.
    for item in entries(&base)? {
        let path = item.path();
        if item.file_name() == "shared" && item.file_type().map_err(|e| e.to_string())?.is_dir() {
            if entries(&path)?.is_empty() { remove_empty_directory(&path)?; }
        } else {
            remove_tree_no_follow(&path)?;
        }
    }
    if base.try_exists().map_err(|e| e.to_string())? && entries(&base)?.is_empty() {
        remove_empty_directory(&base)?;
    }
    notes.push("已清理本机 U 盘版 Claude 专用会话目录，并解除其账号连接。".into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("usb-claude-uninstall-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
    }
    impl Drop for TestDir {
        fn drop(&mut self) { let _ = remove_tree_no_follow(&self.0); }
    }

    fn fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let machine = root.join("CodexUsbClaudeDesktop");
        let image = machine.join("6.28899.6.0");
        let local = root.join("UserA/Local");
        let runtime = local.join("Claude-3p/claude-code/2.1.330/aaaaaaaaaaaa");
        fs::create_dir_all(image.join("app")).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(local.join("CodexAppManager/claude-desktop")).unwrap();
        fs::write(local.join("CodexAppManager/claude-desktop/connection.json"), b"fixture").unwrap();
        fs::write(image.join("release.json"), serde_json::json!({
            "desktop":"6.28899.6.0", "code":"2.1.330", "archive":"a".repeat(64)
        }).to_string()).unwrap();
        fs::write(image.join("app/claude.exe"), b"managed desktop").unwrap();
        fs::write(runtime.join("claude.exe"), b"managed code").unwrap();
        (machine, image, local, runtime)
    }

    fn profile_fixture(data: &Path, helper: &Path, index: serde_json::Value) -> PathBuf {
        let lib = data.join("Claude-3p/configLibrary");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("_meta.json"), index.to_string()).unwrap();
        fs::write(lib.join(format!("{PROFILE}.json")), serde_json::json!({
            "inferenceProvider":"gateway", "inferenceGatewayBaseUrl":"http://127.0.0.1:18443",
            "inferenceCredentialHelper": helper
        }).to_string()).unwrap();
        lib
    }

    #[test]
    fn uninstall_removes_only_this_hosts_managed_chat_history_and_retries_locked_file() {
        let test = TestDir::new();
        let (machine, _, local, _) = fixture(test.path());
        let roaming = test.path().join("Roaming");
        let private = local.join("CodexAppManager/claude-desktop/user-data");
        let second_host = test.path().join("PC-B/Local/CodexAppManager/claude-desktop/user-data");
        let sessions = ["Local/Claude-3p/local-agent-mode-sessions/account/org/local_1.json",
            "Local/Claude-3p/claude-code-sessions/account/org/session.json",
            "Roaming/Claude/IndexedDB/db", "Code/projects/project/1.jsonl"];
        let independent = [local.join("Claude-3p/local-agent-mode-sessions/account/org/local_1.json"),
            roaming.join("Claude/IndexedDB/db"), test.path().join(".claude/projects/project/1.jsonl")];
        for file in sessions.iter().flat_map(|name| [private.join(name),second_host.join(name)])
            .chain(independent.iter().cloned()) {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"fixture history").unwrap();
        }
        let busy = fs::OpenOptions::new().read(true).share_mode(1).open(private.join(sessions[0])).unwrap();
        assert!(remove(&machine, &local, &roaming, false, &mut vec![]).is_err());
        drop(busy);
        remove(&machine, &local, &roaming, false, &mut vec![]).unwrap();
        assert!(!private.exists());
        for path in sessions.map(|s| second_host.join(s)).into_iter().chain(independent) {
            assert_eq!(fs::read(path).unwrap(), b"fixture history");
        }
    }

    #[test]
    fn unlinks_only_our_profiles_and_preserves_personal_selection() {
        use serde_json::{json, Value};
        let test = TestDir::new();
        let (machine, _, local, _) = fixture(test.path());
        let roaming = test.path().join("Roaming");
        let base = local.join("CodexAppManager/claude-desktop");
        for (root, active, tool) in [
            (&local, PROFILE, "Get-UsbClaudeCredential.exe"),
            (&roaming, "personal", "Get-UsbClaudeCredential.ps1"),
        ] {
            let index = json!({"appliedId":active,"entries":[{"id":"personal","name":"mine"},{"id":PROFILE}],"custom":42});
            let lib = profile_fixture(root, &base.join(tool), index);
            fs::write(lib.join("personal.json"), b"{ \"keep\" : true }").unwrap();
        }
        remove(&machine, &local, &roaming, false, &mut vec![]).unwrap();
        for root in [&local, &roaming] {
            let lib = root.join("Claude-3p/configLibrary");
            let index: Value = serde_json::from_slice(&fs::read(lib.join("_meta.json")).unwrap()).unwrap();
            assert_eq!(index["entries"], json!([{"id":"personal","name":"mine"}]));
            assert_eq!(index["custom"], 42);
            assert_eq!(index.get("appliedId").and_then(Value::as_str), (root == &roaming).then_some("personal"));
            assert!(!lib.join(format!("{PROFILE}.json")).exists());
            assert_eq!(fs::read(lib.join("personal.json")).unwrap(), b"{ \"keep\" : true }");
        }
    }

    #[test]
    fn independent_profile_with_same_id_is_untouched() {
        let test = TestDir::new();
        let (machine, _, local, _) = fixture(test.path());
        let lib = profile_fixture(&local, &test.path().join("MyTools/Get-UsbClaudeCredential.exe"),
            serde_json::json!({"appliedId":PROFILE,"entries":[{"id":PROFILE}]}));
        let profile = lib.join(format!("{PROFILE}.json"));
        let index = lib.join("_meta.json");
        let before = (fs::read(&profile).unwrap(), fs::read(&index).unwrap());
        remove(&machine, &local, &test.path().join("Roaming"), false, &mut vec![]).unwrap();
        assert_eq!((fs::read(profile).unwrap(), fs::read(index).unwrap()), before);
    }

    #[test]
    fn locked_profile_index_preserves_helper_until_retry() {
        let test = TestDir::new();
        let (machine, _, local, _) = fixture(test.path());
        let roaming = test.path().join("Roaming");
        let helper = local.join("CodexAppManager/claude-desktop/Get-UsbClaudeCredential.exe");
        fs::write(&helper, b"fixture").unwrap();
        let lib = profile_fixture(&local, &helper, serde_json::json!({"appliedId":PROFILE,"entries":[{"id":PROFILE}]}));
        let index = lib.join("_meta.json");
        let before = fs::read(&index).unwrap();
        let lock = fs::OpenOptions::new().read(true).share_mode(1).open(&index).unwrap();
        assert!(remove(&machine, &local, &roaming, false, &mut vec![]).is_err());
        assert_eq!(fs::read(&index).unwrap(), before);
        assert!(helper.is_file() && lib.join(format!("{PROFILE}.json")).is_file());
        drop(lock);
        remove(&machine, &local, &roaming, false, &mut vec![]).unwrap();
        assert!(!helper.exists() && entries(&lib).unwrap().is_empty());
        remove(&machine, &local, &roaming, false, &mut vec![]).unwrap();
    }

    #[test]
    fn locked_desktop_preserves_receipt_then_uninstalls_both_binaries() {
        let test = TestDir::new();
        let (machine, image, local, runtime) = fixture(test.path());
        let exe = image.join("app/claude.exe");
        let lock = fs::OpenOptions::new().read(true).share_mode(1).open(&exe).unwrap();
        assert!(remove(&machine, &local, &test.path().join("Roaming"), false, &mut vec![]).is_err());
        assert!(image.join("release.json").is_file() && exe.is_file());
        drop(lock);
        remove(&machine, &local, &test.path().join("Roaming"), false, &mut vec![]).unwrap();
        assert!(!image.exists() && !runtime.exists());
        assert!(!local.join("CodexAppManager/claude-desktop").exists());
        remove(&machine, &local, &test.path().join("Roaming"), false, &mut vec![]).unwrap();
    }

    #[test]
    fn shared_windows_install_keeps_other_users_desktop_and_private_runtime() {
        let test = TestDir::new();
        let (machine, image, local, runtime) = fixture(test.path());
        let personal = local.join("AnthropicClaude/app-private");
        fs::create_dir_all(&personal).unwrap();
        fs::write(personal.join("Claude.exe"), b"independent").unwrap();
        let other = test.path().join("UserB/Local/CodexAppManager/claude-desktop");
        let base = local.join("CodexAppManager/claude-desktop");
        let saved = base.join("shared/servers.json");
        fs::create_dir(base.join("shared")).unwrap();
        fs::write(&saved, b"owned definitions").unwrap();
        fs::write(base.join("shared/ready-v1"), b"old binding").unwrap();
        fs::write(base.join("Get-UsbClaudeCredential.exe"), b"managed helper").unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("connection.json"), b"same-account").unwrap();
        let mut notes = vec![];
        remove(&machine, &local, &test.path().join("Roaming"), true, &mut notes).unwrap();
        assert!(image.join("app/claude.exe").is_file() && runtime.join("claude.exe").is_file());
        assert!(personal.join("Claude.exe").is_file() && other.join("connection.json").is_file());
        assert!(!base.join("shared/ready-v1").exists() && !base.join("connection.json").exists());
        assert!(!base.join("Get-UsbClaudeCredential.exe").exists());
        assert_eq!(fs::read(saved).unwrap(), b"owned definitions");
        assert!(notes.iter().any(|s| s.contains("其他 Windows 用户")));
    }

    #[test]
    #[ignore = "requires an extracted official release in a dedicated temporary directory"]
    fn official_desktop_and_code_file_removal() {
        let root = PathBuf::from(std::env::var_os("CAM_QA_CLAUDE_MEDIA_TEMP").unwrap());
        let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = fs::canonicalize(root).unwrap();
        assert_eq!(root.parent(), Some(temp.as_path()));
        let tag = root.file_name().unwrap().to_str().unwrap().strip_prefix("cam-offline-claude-").unwrap();
        uuid::Uuid::parse_str(tag).unwrap();
        let local = root.join("local");
        let machine = root.join("CodexUsbClaudeDesktop");
        let desktop = machine.join("6.28899.6.0/app/claude.exe");
        let code = local.join("Claude-3p/claude-code/2.1.330/9424831ad51c/claude.exe");
        assert!(desktop.metadata().unwrap().len() > 50_000_000);
        assert!(code.metadata().unwrap().len() > 50_000_000);
        for p in [&desktop, &code] {
            use std::io::Read;
            let mut magic = [0; 2];
            fs::File::open(p).unwrap().read_exact(&mut magic).unwrap();
            assert_eq!(&magic, b"MZ");
        }
        let foreign = root.join("other-user/keep.txt");
        let project = root.join("project/keep.txt");
        let helper = local.join("CodexAppManager/claude-desktop/Get-UsbClaudeCredential.exe");
        fs::write(&helper, b"fixture").unwrap();
        let lib = profile_fixture(&local, &helper, serde_json::json!({"appliedId":PROFILE,"entries":[{"id":PROFILE}]}));
        let lock = fs::OpenOptions::new().read(true).share_mode(1).open(&desktop).unwrap();
        assert!(remove(&machine, &local, &root.join("roaming"), false, &mut vec![]).is_err());
        assert!(machine.join("6.28899.6.0/release.json").is_file());
        drop(lock);
        remove(&machine, &local, &root.join("roaming"), false, &mut vec![]).unwrap();
        assert!(!machine.exists() && !code.exists());
        assert!(entries(&lib).unwrap().is_empty());
        assert!(!local.join("CodexAppManager/claude-desktop").exists());
        for p in [project, foreign] {assert_eq!(fs::read(p).unwrap(), b"keep");}
    }

    #[test]
    fn uninstall_offline_sandbox() {
        if std::env::var("CAM_QA_REMOVE_CLAUDE").as_deref() != Ok("offline-guest") { return; }
        assert_eq!(std::env::var("USERNAME").unwrap(), "WDAGUtilityAccount");
        assert!(Path::new("C:/UsbProject/fixture.txt").is_file());
        let root = Path::new("C:/Program Files/CodexUsbClaudeDesktop/6.28899.6.0");
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
        let pair: Release = serde_json::from_slice(&fs::read(root.join("release.json")).unwrap()).unwrap();
        let runtime = local.join("Claude-3p/claude-code").join(&pair.code).join(&pair.archive[..12]);
        assert!(root.join("app/claude.exe").is_file() && runtime.join("claude.exe").is_file());
        let mut notes = vec![];
        run(&mut notes).unwrap();
        assert!(!root.exists() && !runtime.exists(), "{notes:?}");
        assert!(!local.join("CodexAppManager/claude-desktop/connection.json").exists());
        assert!(Path::new("C:/UsbProject/fixture.txt").is_file());
    }
}
