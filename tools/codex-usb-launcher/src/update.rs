#[cfg(feature = "migration")]
use std::{fs, path::PathBuf};
use std::{
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use usb_manager_update::{
    ipc::{self, Outcome},
    *,
};
#[cfg(test)]
#[path = "migration_test.rs"]
mod migration_test;

fn invalid() -> String {
    "管理器更新与本盘不匹配，已保留原版。".into()
}
fn base(root: &Path, args: &[std::ffi::OsString]) -> Result<()> {
    let exe = root.join(MANAGER);
    if !exe.is_file() || !root.join("manifest.json").is_file() || !root.join("payload").is_dir() {
        return Err("未找到完整安装包，请从原 U 盘目录启动。".into());
    }
    Command::new(exe)
        .args(args)
        .current_dir(root)
        .spawn()
        .map_err(ioerr)?;
    Ok(())
}
fn checked_target(volume: &Path, root: &Path, legacy: bool) -> Result<Target> {
    let key = option_env!("CODEX_USB_GUARD_PUBLIC_KEY_B64").ok_or_else(invalid)?;
    let id = option_env!("CODEX_USB_GUARD_PUBLIC_KEY_ID").ok_or_else(invalid)?;
    binding(volume, root, legacy, ipc::ntfs(volume)?, id, key)
}
fn binding(
    volume: &Path,
    root: &Path,
    legacy: bool,
    serial: u32,
    id: &str,
    key: &str,
) -> Result<Target> {
    use codex_usb_license as lic;
    regular(root)?;
    let l: lic::UsbLicense = read_json(&root.join("usb-license.json"))?;
    let relative = root
        .strip_prefix(volume)
        .map_err(|_| invalid())?
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let fp = lic::UsbFingerprint {
        volume_serial: serial,
        anchor_sha256: lic::stable_anchor_sha256(root).map_err(|_| invalid())?,
        bundle_relative_path: relative,
        anchor_schema: 3,
    };
    if l.key_id.as_deref() != Some(id) || lic::validate_license(&l, &fp, Some(key)).is_err() {
        return Err(invalid());
    }
    Target::from_license(&l, legacy)
}
fn fallback(l: &Layout, args: &[std::ffi::OsString]) -> Result<()> {
    if l.target.legacy {
        if checked_target(&l.volume, &l.root, true)? != l.target {
            return Err(invalid());
        }
        let sums =
            String::from_utf8(small(&l.root.join("SHA256SUMS.txt"))?).map_err(|_| invalid())?;
        let (_pin, hash) = locked_hash(&l.root.join(MANAGER))?;
        if !sums
            .lines()
            .any(|row| row.split_whitespace().eq([hash.as_str(), MANAGER]))
        {
            return Err(invalid());
        }
        super::show_error("已恢复原版。需要重新接入时，请运行配套的「开启管理器更新」工具。");
        return base(&l.root, args);
    }
    base(&l.root, args)
}
fn launch(l: &Layout, v: &Version, trial: bool, args: &[std::ffi::OsString]) -> Result<Outcome> {
    let r = l.release(v)?;
    let path = l.slot(v.slot).join(MANAGER);
    let _pin = r.pin(&path)?;
    let mut command = Command::new(path);
    command.args(args).current_dir(&l.root);
    ipc::run_child(l, v, trial, command)
}
fn commit(l: &Layout, old: &State, new: &State) -> Result<()> {
    let _tx = ipc::transaction(l.target.id)?;
    if Layout::load(&l.volume)?.target != l.target
        || l.state()? != *old
        || checked_target(&l.volume, &l.root, l.target.legacy)? != l.target
    {
        return Err(invalid());
    }
    l.commit(new)
}
pub fn run(exe: &Path, mut args: Vec<std::ffi::OsString>) -> Result<()> {
    let root = exe.parent().ok_or_else(invalid)?;
    let volume = drive(exe)?;
    let restart = args.iter().any(|a| a == "--manager-update-restart");
    args.retain(|a| a != "--manager-update-restart");
    if !args.iter().any(|a| a == "--codex-usb-elevated") {
        args.push("--codex-usb-elevated".into())
    }
    let legacy = root == volume;
    if !legacy && !volume.join(ROOT).join("target.json").is_file() {
        return base(root, &args);
    }
    let l = match Layout::load(&volume) {
        Ok(l) if l.launcher().canonicalize().ok().as_deref() == Some(exe) => l,
        _ if !legacy => return base(root, &args),
        _ => return Err(invalid()),
    };
    let _lock = ipc::exclusive(r"Local\AgentUsbManager.Select.v1")?;
    if restart {
        let until = Instant::now() + Duration::from_secs(15);
        while ipc::running() && Instant::now() < until {
            thread::sleep(Duration::from_millis(100))
        }
        if ipc::running() {
            return Ok(());
        }
    }
    let mut s = match l.state() {
        Ok(s) => s,
        Err(_) => return fallback(&l, &args),
    };
    if ipc::running() {
        if s.trial {
            return Err("新版正在打开，请稍候。".into());
        }
        if let Some(active) = &s.active {
            launch(&l, active, false, &args)?;
            return Ok(());
        }
        return fallback(&l, &args);
    }
    if let Some(pending) = s.pending.clone() {
        if s.trial {
            let prev = s.clone();
            s.finish(&pending, false)?;
            commit(&l, &prev, &s)?;
        } else {
            let prev = s.clone();
            s.begin()?;
            commit(&l, &prev, &s)?;
            let result = launch(&l, &pending, true, &args);
            let prev = s.clone();
            match result {
                Ok(Outcome::Ready) => {
                    s.finish(&pending, true)?;
                    commit(&l, &prev, &s)?;
                    return Ok(());
                }
                Ok(Outcome::Restricted) => {
                    s.trial = false;
                    commit(&l, &prev, &s)?;
                    return Ok(());
                }
                Err(e) if ipc::running() => return Err(e),
                _ => {
                    s.finish(&pending, false)?;
                    commit(&l, &prev, &s)?;
                }
            }
        }
        super::show_error("新管理器未能正常启动，已恢复上次可用版本。");
    }
    if let Some(active) = s.active.as_ref() {
        match launch(&l, active, false, &args) {
            Ok(Outcome::Ready | Outcome::Restricted) => return Ok(()),
            Err(e) if ipc::running() => return Err(e),
            _ => (),
        }
        let prev = s.clone();
        s.failed = Some(active.sequence);
        s.active = s.previous.take().filter(|v| l.release(v).is_ok());
        commit(&l, &prev, &s)?;
        if let Some(active) = &s.active {
            if matches!(launch(&l, active, false, &args), Ok(Outcome::Ready)) {
                return Ok(());
            }
        }
        super::show_error("更新文件缺失或损坏，正在打开出厂管理器。");
    }
    fallback(&l, &args)
}

#[cfg(feature = "migration")]
pub fn migrate() -> Result<()> {
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW, System::WindowsProgramming::DRIVE_REMOVABLE,
        UI::WindowsAndMessaging::*,
    };
    const LOADER: &[u8] = include_bytes!(env!("USB_MANAGER_LAUNCHER"));
    const BODY: &[u8] = include_bytes!(env!("USB_MANAGER_BINARY"));
    const META: &[u8] = include_bytes!(env!("USB_MANAGER_RELEASE"));
    if ipc::running() {
        return Err("请先退出 U 盘管理器和受管的 Codex、Claude。".into());
    }
    let release = decode(META)?;
    let mut choices = Vec::new();
    for d in b'A'..=b'Z' {
        let drive = format!("{}:\\", d as char);
        if unsafe { GetDriveTypeW(super::wide_null(&drive).as_ptr()) } != DRIVE_REMOVABLE {
            continue;
        }
        let volume = PathBuf::from(drive);
        let Ok(entries) = fs::read_dir(&volume) else {
            continue;
        };
        for entry in entries.flatten() {
            let root = entry.path();
            if !root.join("usb-license.json").is_file() {
                continue;
            }
            let t = checked_target(&volume, &root, true)?;
            choices.push(Layout::new(&volume, t)?)
        }
    }
    if choices.is_empty() {
        return Err("未找到已签的兼容 U 盘。请确认原安装目录位于盘根目录。".into());
    }
    let mut chosen = None;
    for l in &choices {
        if choices
            .iter()
            .filter(|other| other.volume == l.volume)
            .count()
            != 1
        {
            return Err("同一支盘上有多套发行目录，未执行迁移。".into());
        }
        let text = format!(
            "为 {} 开启管理器更新？\n原安装目录和授权保持不变。\n以后请双击 {} 打开。",
            l.root.display(),
            l.launcher().display()
        );
        let result = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                super::wide_null(&text).as_ptr(),
                super::wide_null("开启管理器更新").as_ptr(),
                MB_YESNOCANCEL | MB_ICONQUESTION,
            )
        };
        if result == IDYES {
            chosen = Some(l);
            break;
        }
        if result != IDNO {
            return Ok(());
        }
    }
    let Some(l) = chosen else { return Ok(()) };
    release.compatible(&l.target)?;
    let _lock = ipc::exclusive(r"Local\AgentUsbManager.Select.v1")?;
    let _tx = ipc::transaction(l.target.id)?;
    if ipc::running() || checked_target(&l.volume, &l.root, true)? != l.target {
        return Err(invalid());
    }
    if release
        .pin_launcher(&l.root.join("CodexDesktopSetup.exe"))
        .is_ok()
    {
        return Err("这支 U 盘已内置管理器更新，请直接打开原目录的 CodexDesktopSetup.exe。".into());
    }
    install(l, &release, LOADER, META, BODY)?;
    let launch = l.launcher();
    drop(_tx);
    drop(_lock);
    Command::new(launch)
        .current_dir(&l.volume)
        .spawn()
        .map_err(ioerr)?;
    Ok(())
}
#[cfg(any(feature = "migration", test))]
fn install(l: &Layout, release: &Release, loader: &[u8], meta: &[u8], body: &[u8]) -> Result<()> {
    release.compatible(&l.target)?;
    let launch = l.launcher();
    if launch.try_exists().map_err(ioerr)? {
        release.pin_launcher(&launch)?;
    } else {
        l.bind()?;
        atomic(&launch, loader)?;
    }
    let _pin = release.pin_launcher(&launch)?;
    l.bind()?;
    let s = l.state()?;
    if s.pending.is_none() && s.high < release.sequence {
        let dl = l.download(meta, body, |_| Ok(()))?;
        l.stage(dl)?;
    }
    Ok(())
}
