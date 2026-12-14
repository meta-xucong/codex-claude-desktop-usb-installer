//! Offline publisher. Secret bytes are supplied only on stdin by the release host.
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::{Signer, SigningKey};
use std::{
    env, fs,
    io::{self, Read},
    path::Path,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = env::args().collect::<Vec<_>>();
    if args[1] == "verify" {
        use usb_manager_update as hot;
        let dir = Path::new(&args[2]);
        let r = hot::decode(&hot::small(&dir.join("release.json"))?)?;
        assert_eq!(r.sequence, hot::sequence());
        let _manager = r.pin(&dir.join(hot::MANAGER))?;
        let _launcher = r.pin_launcher(Path::new(&args[3]))?;
        for base in &args[4..] {
            let anchor = codex_usb_license::stable_anchor_sha256(Path::new(base))?;
            assert!(r.compatible_base_anchors.contains(&anchor));
        }
        println!(
            "Verified manager {} bytes={} baseCount={}",
            r.sequence,
            r.size,
            args.len() - 4
        );
        return Ok(());
    }
    if args[1] == "anchor" {
        println!(
            "{}",
            codex_usb_license::stable_anchor_sha256(Path::new(&args[2]))?
        );
        return Ok(());
    }
    let mut seed = [0u8; 32];
    io::stdin().read_exact(&mut seed)?;
    let key = SigningKey::from_bytes(&seed);
    seed.fill(0);
    let public = BASE64.encode(key.verifying_key().as_bytes());
    if args[1] == "public" {
        println!("{public}");
        return Ok(());
    }
    assert_eq!(args[1], "sign");
    assert_eq!(
        public,
        include_str!("../release.pub").trim(),
        "unexpected release key"
    );
    let payload = fs::read(&args[2])?;
    let mut msg = b"agent-usb-manager-v1\0".to_vec();
    msg.extend_from_slice(&payload);
    let signature = key.sign(&msg);
    let envelope = serde_json::json!({"keyId":"manager-1","payloadBase64":BASE64.encode(payload),"signatureBase64":BASE64.encode(signature.to_bytes())});
    fs::write(&args[3], serde_json::to_vec(&envelope)?)?;
    Ok(())
}
