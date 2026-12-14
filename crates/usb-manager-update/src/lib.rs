//! Portable manager updates. No update file is written inside a signed USB bundle.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[cfg(windows)]
pub mod ipc;
pub type Result<T> = std::result::Result<T, String>;
pub const MANAGER: &str = "CodexAppManager.exe";
pub const BRIDGE: &str = "启动 AGENT.exe";
pub const ROOT: &str = "AGENT-Updates";
pub const LIMIT: u64 = 128 * 1024;
pub const PUBLIC: &str = include_str!("../release.pub");
pub fn sequence() -> u64 {
    include_str!("../sequence.txt")
        .trim()
        .parse()
        .expect("build sequence")
}
pub fn ioerr(e: io::Error) -> String {
    format!("管理器更新文件操作失败（{}）", e)
}
fn invalid() -> String {
    "管理器更新文件无效或不匹配，请重新获取官方更新。".into()
}
pub fn regular(path: &Path) -> Result<()> {
    for p in path.ancestors() {
        if p.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(p) {
            Ok(m) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if m.file_attributes() & 0x400 != 0 {
                        return Err(invalid());
                    }
                }
                if m.is_symlink() {
                    return Err(invalid());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(ioerr(e)),
        }
    }
    Ok(())
}
pub fn small(p: &Path) -> Result<Vec<u8>> {
    regular(p)?;
    let mut bytes = Vec::new();
    File::open(p)
        .map_err(ioerr)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(ioerr)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid());
    }
    Ok(bytes)
}
pub fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> Result<T> {
    serde_json::from_slice(&small(p)?).map_err(|_| invalid())
}
pub fn atomic(p: &Path, data: &[u8]) -> Result<()> {
    regular(p)?;
    let dir = p.parent().ok_or_else(invalid)?;
    fs::create_dir_all(dir).map_err(ioerr)?;
    regular(dir)?;
    let tmp = dir.join(format!(".manager-{}.tmp", Uuid::new_v4()));
    let mut f = File::create_new(&tmp).map_err(ioerr)?;
    let r = f.write_all(data).and_then(|_| f.sync_all());
    drop(f);
    let result = r.and_then(|_| fs::rename(&tmp, p));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.map_err(ioerr)
}
pub fn save<T: Serialize>(p: &Path, data: &T) -> Result<()> {
    atomic(p, &serde_json::to_vec(data).map_err(|_| invalid())?)
}
pub fn locked_hash(path: &Path) -> Result<(File, String)> {
    regular(path)?;
    let mut opts = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(1);
    }
    let mut file = opts.read(true).open(path).map_err(ioerr)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(ioerr)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok((file, hex(&h.finalize())))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Envelope {
    key_id: String,
    payload_base64: String,
    signature_base64: String,
}
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Release {
    pub schema: u32,
    pub product: String,
    pub channel: String,
    pub platform: String,
    pub sequence: u64,
    pub min_launcher: u32,
    pub component: String,
    pub compatible_base_anchors: Vec<String>,
    pub launchers: Vec<String>,
    pub size: u64,
    pub sha256: String,
    pub notes: String,
}
fn hex(raw: &[u8]) -> String {
    raw.iter().map(|n| format!("{n:02x}")).collect()
}
fn digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
#[cfg(not(test))]
pub fn decode(raw: &[u8]) -> Result<Release> {
    verify(raw, PUBLIC.trim())
}
#[cfg(test)]
fn decode(raw: &[u8]) -> Result<Release> {
    verify(raw, &tests::public())
}
#[cfg(test)]
mod tests;
fn verify(raw: &[u8], public: &str) -> Result<Release> {
    if raw.len() as u64 > LIMIT {
        return Err(invalid());
    }
    let e: Envelope = serde_json::from_slice(raw).map_err(|_| invalid())?;
    if e.key_id != "manager-1" {
        return Err(invalid());
    }
    let bytes = B64.decode(e.payload_base64).map_err(|_| invalid())?;
    let sig = Signature::from_slice(&B64.decode(e.signature_base64).map_err(|_| invalid())?)
        .map_err(|_| invalid())?;
    let key = VerifyingKey::from_bytes(
        &B64.decode(public)
            .map_err(|_| invalid())?
            .try_into()
            .map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    let mut msg = b"agent-usb-manager-v1\0".to_vec();
    msg.extend_from_slice(&bytes);
    key.verify_strict(&msg, &sig).map_err(|_| invalid())?;
    let r: Release = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if r.product != "agent-usb-manager"
        || r.platform != "windows-x64"
        || r.component != "manager"
        || r.channel != "stable"
        || r.schema != 1
        || r.min_launcher > 1
        || r.sequence == 0
        || !(1..=256 * 1024 * 1024).contains(&r.size)
        || !digest(&r.sha256)
        || r.launchers.is_empty()
        || r.compatible_base_anchors.is_empty()
    {
        return Err(invalid());
    }
    Ok(r)
}
impl Release {
    pub fn compatible(&self, t: &Target) -> Result<()> {
        if !self.compatible_base_anchors.contains(&t.anchor) {
            return Err("此版本需要升级基础包，已保留当前管理器。".into());
        }
        Ok(())
    }
    pub fn pin_launcher(&self, path: &Path) -> Result<File> {
        let (file, hash) = locked_hash(path)?;
        if !self.launchers.contains(&hash) {
            return Err("管理器入口不匹配，请使用本盘配套的更新入口。".into());
        }
        Ok(file)
    }
    pub fn pin(&self, path: &Path) -> Result<File> {
        let (file, hash) = locked_hash(path)?;
        if hash != self.sha256 || file.metadata().map_err(ioerr)?.len() != self.size {
            return Err(invalid());
        }
        Ok(file)
    }
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    pub id: Uuid,
    pub relative: String,
    pub anchor: String,
    pub legacy: bool,
}
fn valid_relative(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(['\\', ':', '\0'])
        && s.split('/')
            .all(|p| !p.is_empty() && !p.ends_with(['.', ' ']) && !p.eq_ignore_ascii_case(ROOT))
}
impl Target {
    pub fn from_license(l: &codex_usb_license::UsbLicense, legacy: bool) -> Result<Self> {
        if l.fingerprint.anchor_schema != 3 {
            return Err(invalid());
        }
        let target = Self {
            id: l.installation_id.parse().map_err(|_| invalid())?,
            relative: l.fingerprint.bundle_relative_path.clone(),
            anchor: l.fingerprint.anchor_sha256.clone(),
            legacy,
        };
        target.validate()?;
        Ok(target)
    }
    fn validate(&self) -> Result<()> {
        if !valid_relative(&self.relative) || !digest(&self.anchor) {
            return Err(invalid());
        }
        Ok(())
    }
}
#[derive(Debug, Clone)]
pub struct Layout {
    pub volume: PathBuf,
    pub target: Target,
    pub root: PathBuf,
    pub dir: PathBuf,
}
impl Layout {
    pub fn new(volume: &Path, t: Target) -> Result<Self> {
        t.validate()?;
        let root = t
            .relative
            .split('/')
            .fold(volume.to_owned(), |path, part| path.join(part));
        let dir = volume.join(ROOT).join(t.id.to_string());
        regular(&dir)?;
        regular(&root)?;
        Ok(Self {
            volume: volume.to_owned(),
            target: t,
            root,
            dir,
        })
    }
    pub fn load(volume: &Path) -> Result<Self> {
        let t = read_json(&volume.join(ROOT).join("target.json"))?;
        Self::new(volume, t)
    }
    pub fn bind(&self) -> Result<()> {
        let p = self.volume.join(ROOT).join("target.json");
        if p.try_exists().map_err(ioerr)? {
            if read_json::<Target>(&p)? != self.target {
                return Err("本盘已有其他管理器更新记录，请核对发行目录。".into());
            }
            return Ok(());
        }
        if self.dir.try_exists().map_err(ioerr)? {
            return Err("更新目录已存在，请保留现场并核对。".into());
        }
        save(&p, &self.target)
    }
    pub fn launcher(&self) -> PathBuf {
        if self.target.legacy {
            self.volume.join(BRIDGE)
        } else {
            self.root.join("CodexDesktopSetup.exe")
        }
    }
    pub fn slot(&self, slot: Slot) -> PathBuf {
        self.dir.join(match slot {
            Slot::A => "A",
            Slot::B => "B",
        })
    }
    pub fn release(&self, v: &Version) -> Result<Release> {
        let r = decode(&small(&self.slot(v.slot).join("release.json"))?)?;
        r.compatible(&self.target)?;
        if v != &r.version(v.slot) {
            return Err(invalid());
        }
        Ok(r)
    }
    pub fn state(&self) -> Result<State> {
        let p = self.dir.join("state.json");
        let backup = self.dir.join("state.prev");
        if !p.try_exists().map_err(ioerr)? && !backup.try_exists().map_err(ioerr)? {
            return Ok(State::default());
        }
        read_json(&p).or_else(|_| read_json(&backup))
    }
    pub fn commit(&self, s: &State) -> Result<()> {
        let p = self.dir.join("state.json");
        if let Ok(old) = read_json::<State>(&p) {
            save(&self.dir.join("state.prev"), &old)?;
        }
        save(&p, s)
    }
    pub fn download(
        &self,
        raw: &[u8],
        reader: impl Read,
        mut progress: impl FnMut(u64) -> Result<()>,
    ) -> Result<Download> {
        let r = decode(raw)?;
        r.compatible(&self.target)?;
        let _launcher = r.pin_launcher(&self.launcher())?;
        self.bind()?;
        let p = self.dir.join(format!("download-{}.part", Uuid::new_v4()));
        regular(&p)?;
        fs::create_dir_all(&self.dir).map_err(ioerr)?;
        let mut f = File::create_new(&p).map_err(ioerr)?;
        let dl = Download {
            path: p,
            release: r,
            raw: raw.to_vec(),
        };
        let result = copy_checked(reader, &mut f, &dl.release, &mut progress)
            .and_then(|_| f.sync_all().map_err(ioerr));
        drop(f);
        result?;
        Ok(dl)
    }
    pub fn stage(&self, dl: Download) -> Result<State> {
        if dl.path.parent() != Some(self.dir.as_path())
            || Self::load(&self.volume)?.target != self.target
        {
            return Err(invalid());
        }
        let mut s = self.state()?;
        let v = s.prepare(&dl.release)?;
        let dir = self.slot(v.slot);
        regular(&dir)?;
        fs::create_dir_all(&dir).map_err(ioerr)?;
        let exe = dir.join(MANAGER);
        let desc = dir.join("release.json");
        regular(&exe)?;
        regular(&desc)?;
        if exe.exists() || desc.exists() {
            if s.previous.as_ref().map(|a| a.slot) == Some(v.slot) {
                s.previous = None;
                self.commit(&s)?
            }
            if desc.exists() {
                decode(&small(&desc)?)?;
            } else if exe.exists() {
                return Err("更新目录内有未知文件，已保留。".into());
            }
        }
        atomic(&desc, &dl.raw)?;
        fs::rename(&dl.path, &exe).map_err(ioerr)?;
        s.pending = Some(v);
        self.commit(&s)?;
        Ok(s)
    }
}
pub struct Download {
    path: PathBuf,
    release: Release,
    raw: Vec<u8>,
}
impl Drop for Download {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
fn copy_checked(
    mut src: impl Read,
    mut dst: impl Write,
    r: &Release,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    let mut h = Sha256::new();
    let mut count = 0u64;
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = src.read(&mut buf).map_err(ioerr)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        if count > r.size {
            return Err(invalid());
        }
        dst.write_all(&buf[..n]).map_err(ioerr)?;
        h.update(&buf[..n]);
        progress(count)?;
    }
    if count != r.size || hex(&h.finalize()) != r.sha256 {
        return Err(invalid());
    }
    Ok(())
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub slot: Slot,
    pub sequence: u64,
    pub sha256: String,
}
impl Release {
    fn version(&self, slot: Slot) -> Version {
        Version {
            slot,
            sequence: self.sequence,
            sha256: self.sha256.clone(),
        }
    }
}
#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct State {
    pub active: Option<Version>,
    pub previous: Option<Version>,
    pub pending: Option<Version>,
    pub trial: bool,
    pub high: u64,
    pub failed: Option<u64>,
}
impl State {
    fn prepare(&self, r: &Release) -> Result<Version> {
        if self.trial || self.pending.is_some() {
            return Err("已有更新待生效，请先重新打开管理器。".into());
        }
        if r.sequence <= self.high
            || self
                .active
                .as_ref()
                .is_some_and(|v| v.sequence >= r.sequence)
        {
            return Err("此更新已应用或已过期。".into());
        }
        Ok(
            r.version(if self.active.as_ref().is_some_and(|v| v.slot == Slot::A) {
                Slot::B
            } else {
                Slot::A
            }),
        )
    }
    pub fn begin(&mut self) -> Result<Version> {
        if self.trial {
            return Err(invalid());
        }
        let v = self.pending.clone().ok_or_else(invalid)?;
        if self.active.as_ref().is_some_and(|a| a.slot == v.slot) {
            return Err(invalid());
        }
        self.trial = true;
        Ok(v)
    }
    pub fn finish(&mut self, v: &Version, ready: bool) -> Result<()> {
        if !self.trial || self.pending.as_ref() != Some(v) {
            return Err(invalid());
        }
        self.trial = false;
        self.pending = None;
        if ready {
            self.previous = self.active.replace(v.clone());
            self.high = self.high.max(v.sequence);
            self.failed = None
        } else {
            self.failed = Some(v.sequence);
        }
        Ok(())
    }
    pub fn rollback(&mut self) -> Result<()> {
        if self.trial || self.pending.is_some() {
            return Err(invalid());
        }
        let previous = self.previous.clone().ok_or_else(invalid)?;
        if !self
            .active
            .as_ref()
            .is_some_and(|v| v.slot != previous.slot && v.sequence > previous.sequence)
        {
            return Err(invalid());
        }
        self.pending = Some(previous);
        Ok(())
    }
}
pub fn drive(path: &Path) -> Result<PathBuf> {
    let volume = path.ancestors().last().ok_or_else(invalid)?;
    if !volume.has_root() {
        return Err(invalid());
    }
    Ok(volume.to_owned())
}
