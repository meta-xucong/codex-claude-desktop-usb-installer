//! USB manager only. All desktop resources stay anchored at the original release.
use super::usb_guard;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Mutex, OnceLock,
    },
    time::Duration,
};
use usb_manager_update::{self as hot, Layout, Result, Target};

#[cfg(windows)]
static SESSION: OnceLock<(Layout, hot::Version)> = OnceLock::new();
static TRIAL: Mutex<Option<std::fs::File>> = Mutex::new(None);
static READY: AtomicU8 = AtomicU8::new(0);
static CANCEL: AtomicBool = AtomicBool::new(false);
const URL: &str = "https://update.404token.xyz/__usb_manager_update__/stable/windows-x64";
const FALLBACK:&str="https://github.com/meta-xucong/codex-desktop-usb-installer/releases/download/usb-manager-stable";

#[cfg(windows)]
pub fn attach() -> Result<()> {
    let token = std::env::var(hot::ipc::REQUEST).ok();
    if token.is_none() && !usb_guard::signed_required() {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(hot::ioerr)?;
    if let Some(token) = token {
        std::env::remove_var(hot::ipc::REQUEST);
        let session = hot::ipc::accept(&exe, &token)?;
        *TRIAL.lock().unwrap() = session.pipe;
        SESSION
            .set((session.layout, session.version))
            .map_err(|_| "更新入口重复启动".to_string())?;
    } else if exe.ancestors().any(|p| {
        p.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(hot::ROOT))
    }) || !usb_guard::guard_required()
    {
        return Err("请通过本盘的正式入口打开管理器。".into());
    }
    Ok(())
}
pub fn overlay() -> Option<&'static (Layout, hot::Version)> {
    #[cfg(windows)]
    {
        SESSION.get()
    }
    #[cfg(not(windows))]
    {
        None
    }
}
pub fn resource_exe() -> std::io::Result<PathBuf> {
    if let Some((l, _)) = overlay() {
        return Ok(l.root.join(hot::MANAGER));
    }
    std::env::current_exe()
}
pub fn resource_dir(app: &tauri::AppHandle) -> tauri::Result<PathBuf> {
    use tauri::Manager;
    if let Some((l, _)) = overlay() {
        return Ok(l.root.clone());
    }
    app.path().resource_dir()
}
pub fn notify(flag: u8) {
    if overlay().is_none() {
        return;
    }
    let flags = READY.fetch_or(flag, Ordering::AcqRel) | flag;
    if flags & 4 != 0 || flags & 3 == 3 {
        if let Some(mut f) = TRIAL.lock().unwrap().take() {
            let _ = f.write_all(if flags & 4 != 0 { b"X" } else { b"R" });
        }
    }
}
pub fn matches_base(root: &Path, anchor: &str, id: &str) -> bool {
    overlay().is_none_or(|(l, _)| {
        l.target.anchor.eq_ignore_ascii_case(anchor)
            && l.target.id.to_string() == id
            && codex_win_engine::same_windows_path(&l.root, root)
    })
}
fn layout() -> Result<Layout> {
    let id = usb_guard::update_check_identity().map_err(|e| e.to_string())?;
    if !matches_base(
        &id.bundle_root,
        &id.fingerprint.anchor_sha256,
        &id.installation_id,
    ) {
        return Err("当前 U 盘已改变。".into());
    }
    if let Some((l, _)) = overlay() {
        return Ok(l.clone());
    }
    let t = Target {
        id: id.installation_id.parse().map_err(|_| "安装编号无效")?,
        relative: id.fingerprint.bundle_relative_path,
        anchor: id.fingerprint.anchor_sha256,
        legacy: false,
    };
    Layout::new(&hot::drive(&id.bundle_root)?, t)
}
struct Offer {
    layout: Layout,
    raw: Vec<u8>,
    offline: bool,
    nonce: String,
}
static OFFER: Mutex<Option<Offer>> = Mutex::new(None);
fn get(url: &str, sec: u64) -> Result<reqwest::blocking::Response> {
    let client = reqwest::blocking::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(sec))
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() > 4
                || a.url().scheme() != "https"
                || !matches!(
                    a.url().host_str(),
                    Some(
                        "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                            | "update.404token.xyz"
                    )
                )
            {
                a.stop()
            } else {
                a.follow()
            }
        }))
        .build()
        .map_err(|_| "无法初始化更新连接")?;
    let res = client.get(url).send().map_err(|_| "管理器更新源暂不可用")?;
    if !res.status().is_success() {
        return Err(format!("管理器更新源返回 HTTP {}", res.status().as_u16()));
    }
    Ok(res)
}
// Keep an already-applied local package from hiding later online releases.
fn inbox(l: &Layout, floor: u64) -> Result<Option<(Vec<u8>, hot::Release)>> {
    let path = l.volume.join(hot::ROOT).join("inbox").join("release.json");
    if !path.try_exists().map_err(hot::ioerr)? {
        return Ok(None);
    }
    let raw = hot::small(&path)?;
    let r = hot::decode(&raw)?;
    Ok((r.sequence > floor).then_some((raw, r)))
}
fn source(l: &Layout, floor: u64) -> Result<(Vec<u8>, hot::Release, bool)> {
    if let Some((raw, r)) = inbox(l, floor)? {
        return Ok((raw, r, true));
    }
    for prefix in [URL, FALLBACK] {
        if let Ok(res) = get(&format!("{prefix}/latest.json"), 8) {
            let mut buf = Vec::new();
            if res.take(hot::LIMIT + 1).read_to_end(&mut buf).is_ok() {
                if let Ok(r) = hot::decode(&buf) {
                    return Ok((buf, r, false));
                }
            }
        }
    }
    Err("管理器更新源暂不可用，可稍后重试。".into())
}
pub fn check() -> Result<Value> {
    let l = layout()?;
    let s = l.state()?;
    let current = hot::sequence();
    let can_restore =
        s.previous.as_ref().is_some_and(|v| v.sequence < current) && s.pending.is_none();
    let mut out = json!({"current":current,"rollback":can_restore,"kind":"current"});
    if s.active.as_ref() != overlay().map(|(_, v)| v) {
        return Err("请从本盘的新版管理器入口检查更新。".into());
    }
    if let Some(v) = s.pending {
        out["kind"] = json!("pending");
        out["latest"] = json!(v.sequence);
        return Ok(out);
    }
    let (raw, r, offline) = match source(&l, s.high.max(current)) {
        Ok(r) => r,
        Err(e) => {
            out["kind"] = json!("failed");
            out["message"] = json!(e);
            return Ok(out);
        }
    };
    if r.sequence <= s.high.max(current) {
        return Ok(out);
    }
    r.compatible(&l.target)?;
    let nonce = uuid::Uuid::new_v4().to_string();
    out["kind"] = json!("available");
    out["latest"] = json!(r.sequence);
    out["size"] = json!(r.size);
    out["notes"] = json!(r.notes);
    out["token"] = json!(nonce);
    *OFFER.lock().unwrap() = Some(Offer {
        layout: l,
        raw,
        offline,
        nonce,
    });
    Ok(out)
}
pub fn cancel() {
    CANCEL.store(true, Ordering::Release)
}
pub fn apply(token: String, rollback: bool, mut progress: impl FnMut(u64, u64)) -> Result<()> {
    CANCEL.store(false, Ordering::Release);
    let l = layout()?;
    let mut next = l.state()?;
    if next.pending.is_some() || next.trial {
        return Err("更新已准备好，请重开管理器。".into());
    }
    if next.active.as_ref() != overlay().map(|(_, v)| v) {
        return Err("请从当前版本的管理器入口操作。".into());
    }
    let mut dl = None;
    if rollback {
        next.rollback()?;
        let v = next.pending.as_ref().unwrap();
        if v.sequence >= hot::sequence() {
            return Err("无可恢复的旧版本。".into());
        }
        l.release(v)?.pin_launcher(&l.launcher())?;
    } else {
        let offer = OFFER
            .lock()
            .unwrap()
            .take()
            .filter(|o| o.nonce == token && o.layout.target == l.target && o.layout.dir == l.dir)
            .ok_or("请重新检查更新。")?;
        let r = hot::decode(&offer.raw)?;
        if r.sequence <= next.high.max(hot::sequence()) {
            return Err("当前版本无需更新。".into());
        }
        let mut last = 0;
        let mut report = |n: u64| {
            if CANCEL.load(Ordering::Acquire) {
                return Err("下载已取消。".into());
            }
            if n - last >= 256 * 1024 || n == r.size {
                last = n;
                progress(n, r.size)
            }
            Ok(())
        };
        let reader: Box<dyn Read> = if offer.offline {
            let p = l.volume.join(hot::ROOT).join("inbox").join(hot::MANAGER);
            hot::regular(&p)?;
            Box::new(std::fs::File::open(p).map_err(hot::ioerr)?)
        } else {
            let resp = get(&format!("{URL}/{}/{}", r.sequence, hot::MANAGER), 240)
                .or_else(|_| get(&format!("{FALLBACK}/manager-{}.exe", r.sequence), 240))?;
            Box::new(resp)
        };
        dl = Some(l.download(&offer.raw, reader, &mut report)?);
    }
    let _tx =
        super::usb_revocation::acquire_installation_transaction_guard(&l.target.id.to_string())?;
    if layout()?.target != l.target || Layout::load(&l.volume)?.target != l.target {
        return Err("更新时 U 盘已更换。".into());
    }
    if CANCEL.load(Ordering::Acquire) {
        return Err("下载已取消。".into());
    }
    if let Some(dl) = dl {
        l.stage(dl)?;
    } else {
        let mut current = l.state()?;
        current.rollback()?;
        if current != next {
            return Err("待恢复的版本已改变。".into());
        }
        l.commit(&next)?;
    }
    Ok(())
}
#[cfg(windows)]
pub fn restart_if_idle() -> Result<bool> {
    if super::claude_session::keep_background() {
        return Ok(false);
    }
    let l = layout()?;
    let s = l.state()?;
    let v = s.pending.ok_or("更新版本已变化")?;
    let _pin = l.release(&v)?.pin_launcher(&l.launcher())?;
    std::process::Command::new(l.launcher())
        .arg("--manager-update-restart")
        .current_dir(&l.volume)
        .spawn()
        .map_err(hot::ioerr)?;
    Ok(true)
}
