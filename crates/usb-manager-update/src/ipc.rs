//! Local, single-use bootstrap rendezvous. Only the exact child can claim a launch.
use super::*;
use std::{
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{Pipes::*, Threading::*, WindowsProgramming::DRIVE_REMOVABLE},
};
pub const REQUEST: &str = "AGENT_USB_MANAGER_HANDOFF_V1";
pub const SINGLETON: &str = r"Local\CodexUsbInstaller.FullAdmin.v1";
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn last() -> String {
    ioerr(io::Error::last_os_error())
}
pub fn ntfs(volume: &Path) -> Result<u32> {
    let path = wide(&volume.to_string_lossy());
    let mut serial = 0;
    let mut fs = [0u16; 64];
    unsafe {
        if GetDriveTypeW(path.as_ptr()) != DRIVE_REMOVABLE {
            return Err("需要使用已授权的可移动 U 盘。".into());
        }
        if GetVolumeInformationW(
            path.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            64,
        ) == 0
        {
            return Err(last());
        }
    }
    if !String::from_utf16_lossy(&fs[..4]).eq_ignore_ascii_case("ntfs") {
        return Err("仅支持 NTFS U 盘。".into());
    }
    Ok(serial)
}
pub fn running() -> bool {
    unsafe {
        let h = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(SINGLETON).as_ptr());
        if h.is_null() {
            return GetLastError() != ERROR_FILE_NOT_FOUND;
        }
        CloseHandle(h);
        true
    }
}
pub fn exclusive(name: &str) -> Result<OwnedHandle> {
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, wide(name).as_ptr());
        if h.is_null() {
            return Err(last());
        }
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let h = OwnedHandle::from_raw_handle(h);
        if exists {
            return Err("正在切换管理器，请稍候。".into());
        }
        Ok(h)
    }
}
pub fn tx_name(id: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codex-usb-installation-transaction-lock\0");
    hash.update((id.len() as u64).to_le_bytes());
    hash.update(id.as_bytes());
    format!(
        r"Global\CodexUsbInstallTransaction-{}",
        hex(&hash.finalize())
    )
}
pub struct Tx(OwnedHandle);
impl Drop for Tx {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0.as_raw_handle());
        }
    }
}
pub fn transaction(id: Uuid) -> Result<Tx> {
    unsafe {
        let h = CreateMutexW(
            std::ptr::null(),
            0,
            wide(&tx_name(&id.to_string())).as_ptr(),
        );
        if h.is_null() {
            return Err(last());
        }
        let guard = OwnedHandle::from_raw_handle(h);
        match WaitForSingleObject(h, 3000) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Tx(guard)),
            _ => Err("安装或更新正在进行，请稍后再试。".into()),
        }
    }
}
fn pipe_name(id: Uuid) -> String {
    format!(r"\\.\pipe\AgentUsbUpdate-{id}")
}
fn server_image(f: &File) -> Result<PathBuf> {
    unsafe {
        let mut pid = 0;
        if GetNamedPipeServerProcessId(f.as_raw_handle(), &mut pid) == 0 {
            return Err(last());
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(last());
        }
        let _guard = OwnedHandle::from_raw_handle(h);
        let mut buf = [0u16; 32768];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) == 0 {
            return Err(last());
        }
        Ok(PathBuf::from(String::from_utf16_lossy(
            &buf[..len as usize],
        )))
    }
}
pub struct Session {
    pub layout: Layout,
    pub version: Version,
    pub trial: bool,
    pub pipe: Option<File>,
}
pub fn accept(exe: &Path, token: &str) -> Result<Session> {
    accept_at(exe, token, &drive(exe)?)
}
pub(super) fn accept_at(exe: &Path, token: &str, volume: &Path) -> Result<Session> {
    let id = token.parse().map_err(|_| invalid())?;
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(pipe_name(id))
        .map_err(ioerr)?;
    let layout = Layout::load(volume)?;
    let server = server_image(&pipe)?;
    if server.canonicalize().map_err(ioerr)? != layout.launcher().canonicalize().map_err(ioerr)? {
        return Err(invalid());
    }
    let mut msg = vec![0; 4096];
    let len = pipe.read(&mut msg).map_err(ioerr)?;
    let (target, v, trial): (Target, Version, bool) =
        serde_json::from_slice(&msg[..len]).map_err(|_| invalid())?;
    if target != layout.target
        || exe.canonicalize().map_err(ioerr)?
            != layout
                .slot(v.slot)
                .join(MANAGER)
                .canonicalize()
                .map_err(ioerr)?
    {
        return Err(invalid());
    }
    let r = layout.release(&v)?;
    let _locked = r.pin_launcher(&server)?;
    if v.sequence != sequence() {
        return Err(invalid());
    }
    pipe.write_all(b"B").map_err(ioerr)?;
    Ok(Session {
        layout,
        version: v,
        trial,
        pipe: trial.then_some(pipe),
    })
}
pub enum Outcome {
    Ready,
    Exited,
    Restricted,
}
fn connect(f: &mut File, child: &mut Child, deadline: Instant) -> Result<bool> {
    loop {
        if child.try_wait().map_err(ioerr)?.is_some() {
            return Ok(false);
        }
        let mut pid = 0;
        unsafe {
            if GetNamedPipeClientProcessId(f.as_raw_handle(), &mut pid) != 0 && pid == child.id() {
                return Ok(true);
            }
        }
        if Instant::now() > deadline {
            return Err("等待管理器连接超时，请检查当前窗口。".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}
pub fn run_child(
    layout: &Layout,
    v: &Version,
    trial: bool,
    mut command: Command,
) -> Result<Outcome> {
    let id = Uuid::new_v4();
    let h = unsafe {
        CreateNamedPipeW(
            wide(&pipe_name(id)).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            std::ptr::null(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(last());
    }
    let mut f = unsafe { File::from_raw_handle(h) };
    let mut child = command
        .env(REQUEST, id.to_string())
        .spawn()
        .map_err(ioerr)?;
    let deadline = Instant::now() + Duration::from_secs(180);
    if !connect(&mut f, &mut child, deadline)? {
        return Ok(Outcome::Exited);
    }
    let msg = serde_json::to_vec(&(&layout.target, v, trial)).map_err(|_| invalid())?;
    f.write_all(&msg).map_err(ioerr)?;
    loop {
        let mut ack = [0u8; 1];
        match f.read(&mut ack) {
            Ok(1) => match ack[0] {
                b'B' if !trial => return Ok(Outcome::Ready),
                b'B' => (),
                b'R' => return Ok(Outcome::Ready),
                b'X' => return Ok(Outcome::Restricted),
                _ => return Err(invalid()),
            },
            Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA as i32) => (),
            _ => {
                if child.try_wait().map_err(ioerr)?.is_none() {
                    thread::sleep(Duration::from_millis(20))
                }
            }
        }
        if child.try_wait().map_err(ioerr)?.is_some() {
            return Ok(Outcome::Exited);
        }
        if Instant::now() > deadline {
            return Err("管理器尚未确认就绪，已保留原版本。".into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}
