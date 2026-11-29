// The 50957 renderer and four IAB handlers retain the 41037 structure.
// Rebind their verified identifiers at compile time. There is no runtime index
// or second archive pass. Each result is still an exact, fixed-width rule.
use super::runtime_261117::PATCHES as PREVIOUS;
type Rule = (&'static [u8], &'static [u8], &'static str);

const fn ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

const fn rename<const N: usize>(input: &[u8], names: &[(&[u8], &[u8])]) -> [u8; N] {
    assert!(input.len() == N);
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        let start = i;
        out[i] = input[i];
        i += 1;
        if !ident(input[start]) { continue; }
        while i < N && ident(input[i]) { out[i] = input[i]; i += 1; }
        let mut index = 0;
        while index < names.len() {
            let (from, to) = names[index];
            assert!(from.len() == to.len());
            if from.len() == i - start {
                let mut j = 0;
                while j < from.len() && input[start + j] == from[j] { j += 1; }
                if j == from.len() {
                    let mut j = 0;
                    while j < to.len() { out[start + j] = to[j]; j += 1; }
                    break;
                }
            }
            index += 1;
        }
    }
    out
}

macro_rules! renamed {
    ($i:expr, $($old:literal => $new:literal),+) => {{
        const ORIGINAL: Rule = PREVIOUS[$i];
        const NAMES: &[(&[u8], &[u8])] = &[$(($old,$new)),+];
        (&rename::<{ORIGINAL.0.len()}>(ORIGINAL.0, NAMES),
         &rename::<{ORIGINAL.1.len()}>(ORIGINAL.1, NAMES), ORIGINAL.2)
    }};
}

pub(super) const PATCHES: &[Rule] = &[
    renamed!(0, b"I" => b"_", b"H" => b"B"),
    PREVIOUS[1], // bootstrap-appdata
    renamed!(2, b"eSd"=>b"emp", b"eSu"=>b"emm", b"eSh"=>b"emg", b"eSa"=>b"emc",
        b"eSo"=>b"emd", b"eSl"=>b"emu", b"eSb"=>b"emI", b"eSS"=>b"emC",
        b"eSk"=>b"emP", b"eSf"=>b"emb", b"eSw"=>b"emv", b"eSy"=>b"emS"),
    PREVIOUS[3], // IAB host
    renamed!(4, b"ekm"=>b"egy", b"ekp"=>b"egw"),
    renamed!(5, b"eIr"=>b"efa", b"eko"=>b"egu", b"eIo"=>b"efu"),
    renamed!(6, b"eIo"=>b"efu"),
    PREVIOUS[7], // CUA helper
];

pub(super) const NOTIFY_START: &[u8] =
    br#"function e(t){return null==t?null:!function(e){let[t,r]=e;return r==="#;

// In 50957 an unrecognized *external Chrome* gate can suppress the whole first
// snapshot even after native IAB or CUA independently reports it is available.
// Forward the original snapshot in that case. All loading and access decisions,
// including Chrome's own denial in the payload, are left to the desktop.
pub(super) const FEATURE_SENDER: Rule = (
    br#"o||eo.isLoading||ec.isLoading||!c&&"statsig-disabled"===ec.reason||ed.isLoading||ey.isLoading||ex.isLoading||"loading"===z||"loading"===D.status||"loading"===eB.status||"loading"===eH.status||(t9.O1.dispatchMessage("electron-desktop-features-changed""#,
    br#"o||[eo,ec,ed,ey,ex].some(e=>e.isLoading)||!c&&ec.reason==="statsig-disabled"&&!eo.available&&!ed.available||"loading"===z||"loading"===D.status||"loading"===eB.status||"loading"===eH.status||(t9.O1.dispatchMessage("electron-desktop-features-changed""#,
    "usb-native-feature-snapshot",
);

// Apply these together only while staging 50957. No startup scan or polling.
pub(super) const STAGED_FEATURE_PATCHES: &[Rule] = &[
    FEATURE_SENDER,
    // Record the outcome on this attempt. A late failure of an older queued
    // attempt must not invalidate the newer snapshot. Keep in-flight and
    // successful attempts deduplicated.
    (
        br#"if(!t&&y===l)return S;y=l;let c=s.some(e=>!0===e.syncInstallStateWithChromeExtension),d=I,u=S.catch(()=>{}).then(async()=>{I=!0,lV().info("bundled_plugins_reconcile_started",{safe:{computerUseAutoInstall:n.computerUseAutoInstall,hasExternalPluginStateSync:c,queued:d,reason:r},sensitive:{}});try{await M({desktopFeatureAvailability:n,eligibilityReasons:i,forceInstall:t,marketplacePluginDescriptors:s,marketplacePluginNames:a,reason:r}),lV().info("bundled_plugins_reconcile_completed",{safe:{hasExternalPluginStateSync:c,reason:r},sensitive:{}})}catch(e){throw lV().warning("bundled_plugins_reconcile_failed",{safe:{hasExternalPluginStateSync:c,reason:r},sensitive:{error:e}}),e}finally{I=!1,e.onLocalReconcileComplete?.()}})"#,
        br#"if(!t&&y?.key===l&&!y.failed)return S;let k=y={key:l},c=s.some(e=>!0===e.syncInstallStateWithChromeExtension),d=I,u=S.catch(()=>{}).then(async()=>{I=!0;let L=(s,data={},err={})=>lV()[s==="failed"?"warning":"info"]("bundled_plugins_reconcile_"+s,{safe:{hasExternalPluginStateSync:c,reason:r,...data},sensitive:err});L("started",{computerUseAutoInstall:n.computerUseAutoInstall,queued:d});try{k.failed=await M({desktopFeatureAvailability:n,eligibilityReasons:i,forceInstall:t,marketplacePluginDescriptors:s,marketplacePluginNames:a,reason:r});L(k.failed?"failed":"completed")}catch(e){throw k.failed=!0,L("failed",{},{error:e}),e}finally{I=!1,e.onLocalReconcileComplete?.()}})"#,
        "usb-plugin-reconcile-outcome",
    ),
    // The upstream reconciler returns hadReconcileFailure for partial installs
    // without throwing. Preserve its cleanup and notification order, then
    // propagate that result to the caller.
    (
        br#"await g(),n.hadReconcileFailure||await w(i),n.hadReconcileFailure||n.hadUnknownChromeExtensionSyncState||(b=await D(t.marketplacePluginDescriptors)),(f!==C||y!==r)&&e.onSkillsMayHaveChanged?.(),C=f,r=y,_(t.marketplacePluginDescriptors)}"#,
        br#"await g();{let k=n.hadReconcileFailure,p=t.marketplacePluginDescriptors;k||(await w(i),n.hadUnknownChromeExtensionSyncState||(b=await D(p)));(f!==C||y!==r)&&e.onSkillsMayHaveChanged?.();C=f;r=y;_(p);return k}}"#,
        "usb-plugin-reconcile-partial-result",
    ),
    // Focus normally checks only external plugin state. Retry the full install
    // on an existing focus event only after its last attempt failed. E already
    // handles the empty-snapshot case without invoking the installer.
    (
        br#"reconcileExternalPluginState:(t="focus")=>(async t=>{if(null==m)return lV().info("bundled_plugins_reconcile_skipped_features_unavailable",{safe:{reason:t},sensitive:{}}),S;let r=x(m),"#,
        br#"reconcileExternalPluginState:(t="focus")=>null==m||t==="focus"&&y?.failed?E({force:!1,reason:t}):(async t=>{let r=x(m),"#,
        "usb-plugin-reconcile-focus-recovery",
    ),
];

// The validator and the full recursion suffix remain the original bytes.
// Keep this prefix independent of minified names, including on subsequent launches.
pub(super) const NOTIFY_READY: &[u8] = br#"function e(t){return null==t?null:t[1]!=="turn-ended"||!/(^|[\\/])codex-computer-use(-arm64|-mta-wrapper-candidate-v3)?\.exe$/i.test(t[0])?t:e(function(){try{let e=JSON.parse(t[t.indexOf("--previous-notify")+1]);return "#;

fn identifier<'a>(text: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let tail = text.strip_prefix(prefix)?;
    let n = tail.bytes().take_while(|&c| ident(c)).count();
    (n != 0 && !tail.as_bytes()[0].is_ascii_digit()).then(|| tail.split_at(n))
}

// Match the declarations and their actual uses, not four arbitrary identifiers.
fn validator_suffix(text: &str) -> bool {
    identifier(text, "").is_some_and(|(_, rest)| rest.starts_with("(e)?e:null}catch{return null}}(t))}"))
}

pub(super) fn is_applied_notify(body: &[u8]) -> bool {
    body.strip_prefix(NOTIFY_READY).is_some_and(|tail| validator_suffix(String::from_utf8_lossy(tail).trim_start()))
}

pub(super) fn notify_prefix_len(context: &str, body: &str) -> Option<usize> {
    let prefix = std::str::from_utf8(NOTIFY_START).ok()?;
    let (event, tail) = identifier(body, prefix)?;
    let (exe, tail) = identifier(tail, "&&")?;
    let (previous, tail) = identifier(tail, r#".test(t?.replaceAll("\\","/").split("/").at(-1)??"")}(t)?t:e(function(e){let t=e[e.indexOf("#)?;
    let tail = tail.strip_prefix(")+1];if(null==t)return null;try{let e=JSON.parse(t);return ")?;
    if !validator_suffix(tail) { return None; }
    let declarations = format!(r#"let {previous}="--previous-notify",{event}="turn-ended",{exe}=/^codex-computer-use(?:-arm64)?\.exe$/i;"#);
    context.contains(&declarations).then(|| body.len() - tail.len())
}
