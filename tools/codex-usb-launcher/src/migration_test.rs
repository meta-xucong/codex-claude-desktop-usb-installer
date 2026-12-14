use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::SigningKey;
use std::{env, fs, path::PathBuf};

#[test]
#[ignore = "requires a second drive-letter view of an already migrated QA fixture"]
fn read_after_drive_letter_change() {
    let p = PathBuf::from(env::var_os("AGENT_QA_RELOCATED").unwrap());
    let old = PathBuf::from(env::var_os("AGENT_QA_ROOT").unwrap());
    assert_ne!(drive(&p).unwrap(), drive(&old).unwrap());
    let l = Layout::load(&p).unwrap();
    let prior = Layout::load(&old).unwrap();
    let serial = ipc::ntfs(&drive(&p).unwrap()).unwrap();
    assert_eq!(serial.to_string(), env::var("AGENT_QA_SERIAL").unwrap());
    let pubkey = STANDARD.encode(SigningKey::from_bytes(&[21; 32]).verifying_key().as_bytes());
    assert_eq!(l.target, binding(&p,&l.root,l.target.legacy,serial,"offline-qa",&pubkey).unwrap());
    assert_eq!(l.target,prior.target);
    let state=l.state().unwrap();
    assert_eq!(state,prior.state().unwrap());
    let v=state.active.unwrap();
    assert_eq!(v.sequence,sequence());
    let r=l.release(&v).unwrap();
    let _manager=r.pin(&l.slot(v.slot).join(MANAGER)).unwrap();
    let _launcher=r.pin_launcher(&l.launcher()).unwrap();
    println!("Relocated drive: same NTFS serial, license, base, loader, active slot and manager");
}

#[test]
#[ignore = "requires a dedicated removable QA volume, a real signed release and an original bundle"]
fn migrate_offline_release() {
    use codex_usb_license as lic;
    let p = PathBuf::from(env::var_os("AGENT_QA_ROOT").unwrap());
    assert!(p
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("manager-qa-"));
    let serial = ipc::ntfs(&drive(&p).unwrap()).unwrap();
    assert_eq!(serial.to_string(), env::var("AGENT_QA_SERIAL").unwrap());
    let src = PathBuf::from(env::var_os("AGENT_QA_BASE").unwrap());
    let loader = fs::read(env::var_os("USB_MANAGER_LAUNCHER").unwrap()).unwrap();
    let meta = fs::read(env::var_os("USB_MANAGER_RELEASE").unwrap()).unwrap();
    let body = fs::read(env::var_os("USB_MANAGER_BINARY").unwrap()).unwrap();
    let release = decode(&meta).unwrap();
    assert_eq!(release.sequence, sequence());
    fs::create_dir(&p).unwrap();
    let p = fs::canonicalize(p).unwrap();
    assert_eq!(ipc::ntfs(&drive(&p).unwrap()).unwrap(), serial);
    let root = p.join(src.file_name().unwrap());
    fs::create_dir(&root).unwrap();
    let originals = [
        "manifest.json",
        "usb-manifest.json",
        "SHA256SUMS.txt",
        "CodexDesktopSetup.exe",
        "CodexAppManager.exe",
    ];
    for name in originals {
        fs::copy(src.join(name), root.join(name)).unwrap();
    }
    let fp = lic::UsbFingerprint {
        volume_serial: serial,
        anchor_sha256: lic::stable_anchor_sha256(&root).unwrap(),
        bundle_relative_path: root.file_name().unwrap().to_str().unwrap().into(),
        anchor_schema: 3,
    };
    let mut license = lic::new_unsigned_license(fp.clone(), 1456789);
    let key = SigningKey::from_bytes(&[21; 32]);
    let pubkey = STANDARD.encode(key.verifying_key().as_bytes());
    license.key_id = Some("offline-qa".into());
    lic::sign_license(&mut license, &key).unwrap();
    let path = root.join("usb-license.json");
    save(&path, &license).unwrap();
    let old = fs::read(&path).unwrap();
    assert!(binding(
        &p,
        &root,
        true,
        serial.wrapping_add(1),
        "offline-qa",
        &pubkey
    )
    .is_err());
    assert!(binding(
        &p,
        &root,
        true,
        serial,
        "offline-qa",
        option_env!("CODEX_USB_GUARD_PUBLIC_KEY_B64").unwrap()
    )
    .is_err());
    assert!(checked_target(&p, &root, true).is_err());
    let t = binding(&p, &root, true, serial, "offline-qa", &pubkey).unwrap();
    let layout = Layout::new(&p, t).unwrap();
    let _tx = ipc::transaction(layout.target.id).unwrap();
    install(&layout, &release, &loader, &meta, &body).unwrap();
    let s = layout.state().unwrap();
    let v = s.pending.as_ref().unwrap();
    assert!(s.active.is_none());
    let _locked = layout
        .release(v)
        .unwrap()
        .pin(&layout.slot(v.slot).join(MANAGER))
        .unwrap();
    install(&layout, &release, &loader, &meta, &body).unwrap();
    assert_eq!(s, layout.state().unwrap());
    let mut s = s;
    let v = s.begin().unwrap();
    layout.commit(&s).unwrap();
    let mut reopened = Layout::load(&p).unwrap().state().unwrap();
    reopened.finish(&v, true).unwrap();
    layout.commit(&reopened).unwrap();
    install(&layout, &release, &loader, &meta, &body).unwrap();
    assert_eq!(layout.state().unwrap(), reopened);
    assert_eq!(old, fs::read(path).unwrap());
    for name in originals {
        assert!(fs::read(src.join(name)).unwrap() == fs::read(root.join(name)).unwrap());
    }
    assert_eq!(
        layout.target,
        binding(&p, &root, true, serial, "offline-qa", &pubkey).unwrap()
    );
    println!("Verified original entry, manager, v3 metadata, unchanged offline test license and real signed update. No production activation.");
}
