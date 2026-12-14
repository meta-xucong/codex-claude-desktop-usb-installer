use super::*;
use ed25519_dalek::{Signer, SigningKey};
fn key() -> SigningKey {
    SigningKey::from_bytes(&[19; 32])
}
pub fn public() -> String {
    B64.encode(key().verifying_key().as_bytes())
}
fn envelope(r: &Release) -> Vec<u8> {
    let body = serde_json::to_vec(r).unwrap();
    let mut msg = b"agent-usb-manager-v1\0".to_vec();
    msg.extend_from_slice(&body);
    serde_json::to_vec(&serde_json::json!({"keyId":"manager-1","payloadBase64":B64.encode(body),"signatureBase64":B64.encode(key().sign(&msg).to_bytes())})).unwrap()
}
fn target() -> Target {
    Target {
        id: Uuid::new_v4(),
        relative: "usb-model-stream-1214".into(),
        anchor: "b".repeat(64),
        legacy: false,
    }
}
fn release(seq: u64, data: &[u8]) -> Release {
    Release {
        schema: 1,
        product: "agent-usb-manager".into(),
        channel: "stable".into(),
        platform: "windows-x64".into(),
        min_launcher: 1,
        component: "manager".into(),
        sequence: seq,
        size: data.len() as u64,
        sha256: hex(&Sha256::digest(data)),
        launchers: vec![hex(&Sha256::digest(b"trusted launcher"))],
        compatible_base_anchors: vec![target().anchor],
        notes: "QA".into(),
    }
}
fn fixture() -> Layout {
    let path = std::env::temp_dir().join(format!("usb-update-{}", Uuid::new_v4()));
    let l = Layout::new(&path, target()).unwrap();
    fs::create_dir_all(&l.root).unwrap();
    atomic(&l.launcher(), b"trusted launcher").unwrap();
    l
}
fn stage(l: &Layout, n: u64) -> State {
    let data = n.to_le_bytes();
    let dl = l
        .download(&envelope(&release(n, &data)), &data[..], |_| Ok(()))
        .unwrap();
    l.stage(dl).unwrap()
}
fn done(l: &Layout, mut s: State, ready: bool) -> State {
    let v = s.begin().unwrap();
    l.commit(&s).unwrap();
    let mut s = l.state().unwrap();
    let r = l.release(&v).unwrap();
    r.pin(&l.slot(v.slot).join(MANAGER)).unwrap();
    s.finish(&v, ready).unwrap();
    l.commit(&s).unwrap();
    s
}
#[test]
fn repeated_upgrade_rollback_and_replay() {
    let l = fixture();
    for (n, slot) in [(1, Slot::A), (2, Slot::B), (3, Slot::A)] {
        let s = done(&l, stage(&l, n), true);
        assert_eq!(s.active.as_ref().unwrap().slot, slot);
        assert_eq!(s.high, n);
    }
    let mut s = l.state().unwrap();
    s.rollback().unwrap();
    l.commit(&s).unwrap();
    let s = done(&l, s, true);
    assert_eq!(s.active.unwrap().sequence, 2);
    assert!(l.state().unwrap().prepare(&release(3, b"old")).is_err());
    assert_eq!(done(&l, stage(&l, 4), true).active.unwrap().sequence, 4);
}
#[test]
fn wrong_key_wrong_model_and_invalid_paths() {
    let mut r = release(1, b"expected");
    let raw = envelope(&r);
    assert!(verify(&raw, PUBLIC.trim()).is_err());
    assert!(verify(&raw, &public()).is_ok());
    r.component = "powershell".into();
    assert!(decode(&envelope(&r)).is_err());
    for path in [
        "",
        "../old",
        "a:/dir",
        "dir/../usb",
        "AGENT-Updates",
        "usb/./data",
        "\\other",
        "/other",
    ] {
        let mut t = target();
        t.relative = path.into();
        assert!(t.validate().is_err())
    }
}
#[test]
fn interruptions_keep_existing_and_no_duplicate_trials() {
    let l = fixture();
    let orig = done(&l, stage(&l, 1), true);
    let dl = envelope(&release(2, b"hello"));
    assert!(l.download(&dl, &b"hell"[..], |_| Ok(())).is_err());
    assert!(l
        .download(&dl, &b"hello"[..], |_| Err("cancelled".into()))
        .is_err());
    assert_eq!(l.state().unwrap(), orig);
    let mut next = stage(&l, 2);
    assert_eq!(l.state().unwrap().active, orig.active);
    let v = next.begin().unwrap();
    l.commit(&next).unwrap();
    let mut recovery = l.state().unwrap();
    assert!(recovery.begin().is_err());
    recovery.finish(&v, false).unwrap();
    l.commit(&recovery).unwrap();
    assert_eq!(l.state().unwrap().active, orig.active);
    assert_eq!(done(&l, stage(&l, 3), true).active.unwrap().sequence, 3);
}
#[test]
fn rejects_replaced_candidate_and_broken_state() {
    let l = fixture();
    let s = done(&l, stage(&l, 1), true);
    let next = stage(&l, 2);
    let v = next.pending.unwrap();
    let p = l.slot(v.slot).join(MANAGER);
    fs::write(&p, "tamper").unwrap();
    assert!(l.release(&v).unwrap().pin(&p).is_err());
    fs::write(l.dir.join("state.json"), b"{").unwrap();
    assert_eq!(l.state().unwrap().active, s.active);
    let other = Layout::new(&l.volume, target()).unwrap();
    assert!(other.bind().is_err());
}
#[test]
fn wrong_anchor_does_not_touch_anything() {
    let l = fixture();
    let mut r = release(1, b"a");
    r.compatible_base_anchors = vec!["e".repeat(64)];
    assert!(l.download(&envelope(&r), &b"a"[..], |_| Ok(())).is_err());
    assert!(!l.volume.join(ROOT).exists());
}
#[cfg(windows)]
#[test]
fn child() {
    let Some(vol) = std::env::var_os("AGENT_QA_CHILD") else {
        return;
    };
    let mut session = ipc::accept_at(
        &std::env::current_exe().unwrap(),
        &std::env::var(ipc::REQUEST).unwrap(),
        Path::new(&vol),
    )
    .unwrap();
    if let Some(mut f) = session.pipe.take() {
        f.write_all(b"R").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150))
    }
}
#[cfg(windows)]
#[test]
fn physical_or_isolated_volume() {
    use codex_usb_license as lic;
    use std::process::Command;
    if let Some(qa) = std::env::var_os("AGENT_QA_PARENT") {
        let p = PathBuf::from(qa);
        let l = Layout::load(&p).unwrap();
        let data = fs::read(l.launcher()).unwrap();
        let mut r = release(sequence(), &data);
        r.launchers = vec![r.sha256.clone()];
        r.compatible_base_anchors = vec![l.target.anchor.clone()];
        let dl = l.download(&envelope(&r), &data[..], |_| Ok(())).unwrap();
        let mut state = l.stage(dl).unwrap();
        let v = state.begin().unwrap();
        l.commit(&state).unwrap();
        let path = l.slot(v.slot).join(MANAGER);
        let _locked = l.release(&v).unwrap().pin(&path).unwrap();
        let mut cmd = Command::new(path);
        cmd.args(["--exact", "tests::child", "--nocapture"])
            .env("AGENT_QA_CHILD", &p);
        assert!(matches!(
            ipc::run_child(&l, &v, true, cmd).unwrap(),
            ipc::Outcome::Ready
        ));
        state.finish(&v, true).unwrap();
        l.commit(&state).unwrap();
        return;
    }
    let folder = std::env::var_os("AGENT_QA_ROOT").map(PathBuf::from);
    let mut serial = 1234;
    let path = if let Some(p) = folder {
        serial = ipc::ntfs(&drive(&p).unwrap()).unwrap();
        assert_eq!(
            serial.to_string(),
            std::env::var("AGENT_QA_SERIAL").unwrap()
        );
        assert!(p
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("manager-qa-"));
        p
    } else {
        std::env::temp_dir().join(format!("manager-qa-{}", Uuid::new_v4()))
    };
    fs::create_dir(&path).unwrap();
    let mut t = target();
    t.legacy = true;
    let source = std::env::var_os("AGENT_QA_BASE").map(PathBuf::from);
    if let Some(src) = &source {
        t.relative = src.file_name().unwrap().to_str().unwrap().into();
    }
    let root = path.join(&t.relative);
    fs::create_dir(&root).unwrap();
    if let Some(src) = source {
        for name in ["manifest.json", "usb-manifest.json", "SHA256SUMS.txt"] {
            fs::copy(src.join(name), root.join(name)).unwrap();
        }
        t.anchor = lic::stable_anchor_sha256(&root).unwrap();
    }
    let fp = lic::UsbFingerprint {
        volume_serial: serial,
        anchor_sha256: t.anchor.clone(),
        bundle_relative_path: t.relative.clone(),
        anchor_schema: 3,
    };
    let mut license = lic::new_unsigned_license(fp.clone(), 1234567);
    license.key_id = Some("offline-test".into());
    lic::sign_license(&mut license, &key()).unwrap();
    t.id = license.installation_id.parse().unwrap();
    let l = Layout::new(&path, t).unwrap();
    save(&root.join("usb-license.json"), &license).unwrap();
    let raw = small(&root.join("usb-license.json")).unwrap();
    let host_settings = path.join("host-A");
    let second = path.join("host-B");
    atomic(&host_settings.join("models.json"), b"existing-models").unwrap();
    atomic(&second.join("alchemy.json"), b"existing-settings").unwrap();
    fs::copy(std::env::current_exe().unwrap(), l.launcher()).unwrap();
    l.bind().unwrap();
    for n in [1, 2, 3] {
        let data = n.to_string();
        let mut r = release(n, data.as_bytes());
        r.compatible_base_anchors = vec![fp.anchor_sha256.clone()];
        r.launchers = vec![locked_hash(&l.launcher()).unwrap().1];
        if n == 3 {
            let prev = l.state().unwrap();
            assert!(l.download(&envelope(&r), &b""[..], |_| Ok(())).is_err());
            assert_eq!(l.state().unwrap(), prev);
            let trial = l
                .download(&envelope(&r), data.as_bytes(), |_| Ok(()))
                .unwrap();
            let mut s = l.stage(trial).unwrap();
            let v = s.begin().unwrap();
            l.commit(&s).unwrap();
            let mut restart = Layout::load(&path).unwrap().state().unwrap();
            assert!(restart.begin().is_err());
            restart.finish(&v, false).unwrap();
            l.commit(&restart).unwrap();
            assert_eq!(l.state().unwrap().active, prev.active);
            r.sequence = 4;
        }
        let dl = l
            .download(&envelope(&r), data.as_bytes(), |_| Ok(()))
            .unwrap();
        let s = l.stage(dl).unwrap();
        let s = done(&l, s, true);
        assert_eq!(s.active.unwrap().sequence, r.sequence);
    }
    assert!(Command::new(l.launcher())
        .args([
            "--exact",
            "tests::physical_or_isolated_volume",
            "--nocapture"
        ])
        .current_dir(&second)
        .env("AGENT_QA_PARENT", &path)
        .status()
        .unwrap()
        .success());
    let reopened = Layout::load(&path).unwrap();
    let s = reopened.state().unwrap();
    assert_eq!(s.active.unwrap().sequence, sequence());
    let old = small(&root.join("usb-license.json")).unwrap();
    assert_eq!(old, raw);
    let l2: lic::UsbLicense = serde_json::from_slice(&old).unwrap();
    lic::validate_license(&l2, &fp, Some(&public())).unwrap();
    let mut wrong = fp.clone();
    wrong.volume_serial += 1;
    assert!(lic::validate_license(&l2, &wrong, Some(&public())).is_err());
    assert_eq!(
        small(&host_settings.join("models.json")).unwrap(),
        b"existing-models"
    );
    assert_eq!(
        small(&second.join("alchemy.json")).unwrap(),
        b"existing-settings"
    );
    println!("PASS original metadata + unchanged license + A/B/A/B + native IPC + independent application data + rejected changed serial");
}
