use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use aho_corasick::AhoCorasick;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app_version::read_codex_app_version_from_install_root;
use crate::msix::{parse_appx_manifest_xml, MsixIdentity};
use crate::process::{
    hidden_command, spawn_and_require_liveness, LivenessResult, PORTABLE_LIVENESS_WINDOW,
};
#[cfg(windows)]
use crate::process::{run_capturing, RunLimits};
use crate::EngineError;

#[path = "portable_runtime_261111.rs"]
mod runtime_261111;
#[path = "portable_runtime_261117.rs"]
mod runtime_261117;
#[path = "portable_runtime_261120.rs"]
mod runtime_261120;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableInstallReport {
    pub success: bool,
    pub install_root: String,
    pub executable_path: Option<String>,
    pub version: String,
    pub backup_path: Option<String>,
    pub shortcut_created: bool,
    pub uninstall_entry_created: bool,
    pub relaunched: bool,
    pub message: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableUninstallReport {
    pub success: bool,
    #[serde(default)]
    pub partial: bool,
    pub install_root: String,
    pub removed_files: bool,
    pub removed_shortcut: bool,
    pub removed_uninstall_entry: bool,
    pub purged_user_data: bool,
    pub message: String,
    pub notes: Vec<String>,
}

/// Controls the side effects around a portable payload swap.
///
/// The ordinary desktop manager keeps the historical behaviour: close the
/// existing process, launch-probe the new tree, optionally relaunch it, and
/// publish shell metadata.  The USB product deliberately uses a stricter
/// profile: the verified payload is installed on removable media without
/// starting Codex before CCSwitch is configured, and without publishing a
/// direct Start Menu/uninstall entry that could bypass the USB manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableInstallOptions {
    pub close_running: bool,
    pub launch_health_check: bool,
    pub relaunch: bool,
    pub create_shell_metadata: bool,
    /// Optional USB direct-entry shim copied into the declared MSIX entry
    /// point during the same transactional payload preparation. The original
    /// executable is kept as a non-`.exe` payload file for manager-only launch.
    pub usb_entry_shim: Option<PathBuf>,
}

impl PortableInstallOptions {
    fn legacy(manage_process: bool, relaunch: bool) -> Self {
        Self {
            close_running: manage_process,
            launch_health_check: manage_process,
            relaunch: manage_process && relaunch,
            create_shell_metadata: true,
            usb_entry_shim: None,
        }
    }

    pub const fn usb_offline() -> Self {
        Self {
            // The app layer closes the freshly detected previous install before
            // entering the transaction, including an old MSIX registration.
            close_running: false,
            // Do not start Codex until CCSwitch/API configuration is complete.
            // Static payload integrity is still checked below.
            launch_health_check: false,
            relaunch: false,
            // A direct shortcut would bypass the USB lease/watchdog. The fixed
            // bundle remains the supported launcher and uninstaller.
            create_shell_metadata: false,
            usb_entry_shim: None,
        }
    }
}

struct PreparedPortable {
    payload_dir: PathBuf,
    identity: MsixIdentity,
}

/// Progress reported while the verified MSIX archive is being unpacked into
/// the transactional portable payload.  The byte total is calculated from the
/// ZIP central directory before the first write, so the UI can show a real
/// percentage even when the destination is a slow removable drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortableInstallStage {
    Extracting,
    StartupCompatibility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortableExtractionProgress {
    pub stage: PortableInstallStage,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub files_completed: u64,
}

pub type PortableExtractionProgressObserver<'a> =
    dyn Fn(PortableExtractionProgress) -> Result<(), EngineError> + 'a;

fn io_err(context: &str, err: impl ToString) -> EngineError {
    EngineError::Io(format!("{context}: {}", err.to_string()))
}

const EXTRACT_FILE_CREATE_RETRIES: usize = 3;
const EXTRACTION_COPY_BUFFER_BYTES: usize = 1024 * 1024;
const EXTRACTION_PROGRESS_BYTES: u64 = 4 * 1024 * 1024;
const EXTRACTION_PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

// Codex's packaged Electron shell queries the Windows MSIX package identity
// during bootstrap and initializes the in-app updater before it starts the
// actual UI.  A payload extracted from MSIX and launched from a USB directory
// has no package identity, so the native call can throw
// `APPMODEL_ERROR_NO_PACKAGE` and leave the user with a black window and a
// "ChatGPT failed to start" dialog.  The manager owns updates for a portable
// tree; package-dependent updater bootstrap must therefore be skipped for this
// launch form.
//
// Keep the replacement the same length as the minified call.  ASAR stores file
// contents at fixed offsets, so an in-place patch preserves the archive header
// and every other file offset without rebuilding (or re-signing) the payload.
const CODEX_ASAR_UPDATER_MARKER: &[u8] = b"getCurrentPackageFamily";
const CODEX_ASAR_UPDATER_CALLS: &[&[u8]] = &[
    b"await o.initialize();",
    // Keep a few minifier-safe fallbacks for upstream builds that rename the
    // destructured sparkle manager binding while leaving the bootstrap shape
    // unchanged.
    b"await t.initialize();",
    b"await e.initialize();",
    b"await i.initialize();",
];
const CODEX_ASAR_UPDATER_PATCH_PREFIX: &[u8] = b"await 0/*USB*/;";
const CODEX_ASAR_PACKAGE_FAMILY_CALL: &[u8] = b"OT()?.getCurrentPackageFamily()";
const CODEX_ASAR_PACKAGE_FAMILY_PATCH_PREFIX: &[u8] = b"void 0/*USB*/";
// Newer Codex builds route this query through the updater's native add-on.
// Returning an empty string makes the updater's existing "no package family"
// branch exit normally when running from an extracted, unpackaged tree.
const CODEX_ASAR_NATIVE_PACKAGE_FAMILY_CALL: &[u8] =
    b"this.options.nativeAddon.getCurrentPackageFamily()";
const CODEX_ASAR_NATIVE_PACKAGE_FAMILY_PATCH_PREFIX: &[u8] = b"\"\"/*USB-NOPACKAGE*/";

// The bundled Electron bridge starts the native Codex app-server with
// Node's `child_process.spawn`.  On Windows `resources/codex.exe` is a
// console-subsystem binary, so the spawn must carry `windowsHide: true` at
// the actual child-creation boundary.  `stdio: "pipe"` is equivalent to the
// original three-element pipe array and is one byte shorter than the complete
// replacement, which lets us patch the minified ASAR in place without moving
// offsets or invalidating the signed MSIX archive before extraction.
const CODEX_ASAR_CONSOLE_SPAWN_CALLS: &[(&[u8], &[u8])] = &[
    // Codex 26.917 adds an explicit cwd after the inherited environment.
    // Keep the replacement fixed-width so the extracted ASAR remains a
    // byte-for-byte layout-preserving patch on the removable install.
    (
        b"stdio:[`pipe`,`pipe`,`pipe`],env:this.options.env,cwd:this.options.cwd",
        b"stdio:\"pipe\",windowsHide:!0,env:this.options.env,cwd:this.options.cwd",
    ),
    (
        b"stdio:[\"pipe\",\"pipe\",\"pipe\"],env:this.options.env,cwd:this.options.cwd",
        b"stdio:\"pipe\",windowsHide:!0,env:this.options.env,cwd:this.options.cwd",
    ),
    (
        b"stdio:['pipe','pipe','pipe'],env:this.options.env,cwd:this.options.cwd",
        b"stdio:\"pipe\",windowsHide:!0,env:this.options.env,cwd:this.options.cwd",
    ),
    (
        b"stdio:[`pipe`,`pipe`,`pipe`],env:this.options.env",
        b"stdio:\"pipe\",windowsHide:!0,env:this.options.env",
    ),
    (
        b"stdio:[\"pipe\",\"pipe\",\"pipe\"],env:this.options.env",
        b"stdio:\"pipe\",windowsHide:!0,env:this.options.env",
    ),
    (
        b"stdio:['pipe','pipe','pipe'],env:this.options.env",
        b"stdio:\"pipe\",windowsHide:!0,env:this.options.env",
    ),
];
const CODEX_ASAR_CONSOLE_SPAWN_SENTINEL: &[u8] =
    b"stdio:\"pipe\",windowsHide:!0,env:this.options.env";
const CODEX_ASAR_CONSOLE_SPAWN_CWD_SENTINEL: &[u8] =
    b"stdio:\"pipe\",windowsHide:!0,env:this.options.env,cwd:this.options.cwd";

// Codex's open-in-targets helper wraps .cmd/.bat launches in cmd.exe.  The
// helper used to pass only `stdio` and `env`, so Windows could allocate a
// console for cmd.exe before the process-tree watcher had a chance to hide it.
// Keep the edit fixed-width while retaining Codex's Windows command resolver.
// That resolver applies PATH/PATHEXT and is required for custom targets whose
// configured command is a bare `.cmd`/`.bat` name. `windowsHide:1` is
// intentional; Node treats any truthy value as enabled and the one-character
// form fits the in-place extracted-ASAR patch.
const CODEX_ASAR_GENERIC_SPAWN_CALLS: &[(&[u8], &[u8])] = &[
    // This is the complete minified bridge around the generic Zi() helper.
    // Keep the replacement no wider than the source bytes so the extracted
    // ASAR can be repaired without rebuilding its header and file offsets.
    // `Ane` still receives the resolved command, the normalized environment's
    // ComSpec (with its existing `cmd.exe` fallback), and the original stdio
    // expression.  Calling the imported spawn function directly is equivalent
    // here: Node's child_process.spawn does not depend on a receiver object.
    (
        b"o=n.Bi(r?.env??process.env),s=Ane(process.platform,n.qn.resolve(e,{env:o})??e,t,process.env.ComSpec),c=(0,P.spawn)(s.command,s.args,{stdio:r?.stdin==null?`ignore`:[`pipe`,`ignore`,`ignore`],env:o})",
        b"o=n.Bi(r?.env??process.env),s=Ane(process.platform,n.qn.resolve(e,{env:o})??e,t,o.ComSpec),c=P.spawn(s.command,s.args,{windowsHide:1,stdio:r?.stdin==null?`ignore`:[`pipe`,`ignore`,`ignore`],env:o})",
    ),
];
const CODEX_ASAR_GENERIC_SPAWN_SENTINEL: &[u8] =
    b"o=n.Bi(r?.env??process.env),s=Ane(process.platform,n.qn.resolve(e,{env:o})??e,t,o.ComSpec),c=P.spawn(s.command,s.args,{windowsHide:1,stdio:r?.stdin==null?`ignore`:[`pipe`,`ignore`,`ignore`],env:o})";

// A few Codex sidecars are shipped as Windows console-subsystem PE files.
// Node's `windowsHide` option covers children created through the patched
// app-server bridge, but it cannot change a sidecar that creates its own
// console before that bridge is reached.  The USB payload is an extracted,
// manager-owned copy (the source MSIX remains Authenticode-verified), so the
// following known sidecars can be made GUI-subsystem at install/launch
// time.  The edit changes only the two-byte PE OptionalHeader.Subsystem field,
// preserves file length and is idempotent.
// Keep codex-code-mode-host.exe out of this list: it is Codex's stdio-based
// local tool host, so preserve its upstream console subsystem and handles.
const CODEX_CONSOLE_SUBSYSTEM_EXECUTABLES: &[&str] = &[
    "codex.exe",
    "codex-windows-sandbox-service.exe",
    "codex-windows-sandbox-setup.exe",
    "rg.exe",
    "app.asar.unpacked/node_modules/node-pty/build/Release/winpty-agent.exe",
    "cua_node/bin/node.exe",
    "cua_node/bin/node_repl.exe",
    "cua_node/bin/node_modules/@oai/cua/bin/windows/codex-computer-use.exe",
    "cua_node/bin/node_modules/@oai/sky/bin/windows/codex-computer-use.exe",
    "cua_node/bin/node_modules/@oai/sky/bin/windows/swift/x64/codex-computer-use-swift.exe",
    "plugins/openai-bundled/plugins/chrome/extension-host/windows/x64/extension-host.exe",
    "plugins/openai-bundled/plugins/latex/bin/tectonic.exe",
];

// The bundled codex_app MCP server ships as a .cmd launcher. Starting that
// launcher through cmd.exe creates a visible conhost before Codex's native
// process hiding logic can run, including when the server restarts on a new
// conversation. Invoke the already-bundled, GUI-subsystem CUA Node directly.
const CODEX_APP_TOOLS_MCP_CONFIG: &str = "plugins/openai-bundled/plugins/codex-app-tools/.mcp.json";
const CODEX_APP_TOOLS_MCP_OLD_COMMAND: &str = "cmd.exe";
const CODEX_APP_TOOLS_MCP_OLD_ARGS: &[&str] = &[
    "/d",
    "/s",
    "/c",
    "call",
    "./scripts/launch_codex_app_tools_mcp.cmd",
    "./server.mjs",
];
const CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_CALL: &[u8] = b"f||_e.isLoading||ve.isLoading||!p&&ve.reason===`statsig-disabled`||ye.isLoading||Ee.isLoading||Oe.isLoading||U===`loading`||L.status===`loading`||Je.status===`loading`||Ye.status===`loading`";
const CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT: &[u8] = b"f||_e.isLoading||ve.isLoading||ye.isLoading||Ee.isLoading||Oe.isLoading||U===`loading`||L.status===`loading`||Je.status===`loading`||Ye.status===`loading`";
// The Windows native-pipe path resolves this helper in Electron's main bundle
// rather than through Sky's package_bin override. Keep the same explicit USB
// experiment override available to that resolver without changing its normal
// bundled path, architecture selection, or component record.
const CODEX_ASAR_CUA_HELPER_RESOLVER_CALL: &[u8] = br#"function qe(e,t=process.arch){let n=Qe(e,[`bin`,`windows`,t===`arm64`?`codex-computer-use-arm64.exe`:`codex-computer-use.exe`]);return U({component:`cua-helper`,executablePath:n}),n}"#;
const CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT: &[u8] = br#"function qe(e){return U({component:`cua-helper`,executablePath:e=process.env.OAI_SKY_WINDOWS_BIN||Qe(e,[`bin/windows/codex-computer-use${process.arch[0]==`a`?`-arm64`:``}.exe`])}),e}"#;

// Sky 0.7.12 captures a monitor and crops the target bounds. Screenshot
// requests must activate the target first; text-only observation stays passive.
const CODEX_CUA_CLIENT_BASE: &str = "cua_node/bin/node_modules/@oai/sky/dist/project/cua/sky_js/src/targets/windows/internal/computer_use_client_base.js";
const CODEX_CUA_CAPTURE_CALL: &str = r#"const r=f(n),o=function(e,t,{include_screenshot:i})"#;
const CODEX_CUA_CAPTURE_REPLACEMENT: &str = r#"const r=f(n);if(e)yield this.activate_window({window:r});const o=function(e,t,{include_screenshot:i})"#;
const CODEX_CUA_CAPTURE_261111_CALL: &str = r#"const r=m(n),o=function(e,t,{include_screenshot:i})"#;
const CODEX_CUA_CAPTURE_261111_REPLACEMENT: &str = r#"const r=m(n);if(e)yield this.activate_window({window:r});const o=function(e,t,{include_screenshot:i})"#;

// The USB helper override must be recognized by the existing notify unwrap
// path; otherwise every startup nests another copy of the same CUA hook.
const CODEX_ASAR_CUA_NOTIFY_UNWRAP_CALL: &[u8] = br#"function Ls(e){return e==null?null:Dre(e)?Ls(Ore(e)):e}function Dre(e){let[t,n]=e;return n===Is&&Sre.test(t?.replaceAll(`\\`,`/`).split(`/`).at(-1)??``)}function Ore(e){let t=e[e.indexOf(Fs)+1];if(t==null)return null;try{let e=JSON.parse(t);return Rs(e)?e:null}catch{return null}}"#;
const CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT: &[u8] = br#"function Ls(e){return e==null?null:Dre(e)?Ls(Ore(e)):e}function Dre([e,t]){return t===Is&&/^codex-computer-use(-arm64|-mta-wrapper-candidate-v3)?\.exe$/i.test(e?.split(/[\\/]/).pop())}function Ore(e){try{let t=JSON.parse(e[e.indexOf(Fs)+1]);return Rs(t)?t:null}catch{return null}}"#;

// The UI catalog must share the existing bundled-plugin reconciliation barrier
// already used by turn preparation. Missing durable ChatGPT authentication is
// login-required, not a transient connection error to retry on a timer.
// Exact pinned forms only; fixed width preserves the extracted ASAR layout.
// Renderer IPC bypasses the hosted manager; use the same reconciliation barrier.
const CODEX_ASAR_USB_UI_MCP_DISCOVERY_CALL: &[u8] = br#"case`mcp-request`:{Jq().debug(`app_server.bridge_received`,{safe:{messageType:`mcp-request`,requestId:String(n.request.id),method:n.request.method,originWebcontentsId:e.id,originHostId:n.hostId},sensitive:{}});let t=n.request;if(i.zi(n.hostId)){let r=Sb.send(n.request);if(r.type===`response`){this.sendAppServerResponseToView(e,n.hostId,n.request.method,r.response,n.request.trace,n.priority);break}t=r.request}try{let r=()=>this.getAppServerConnection(n.hostId).handleClientRequest(new Cq(e,this.chunkedMessageSender),t,{coalesce:n.coalesce,priority:n.priority,source:n.source,timeoutMs:n.timeoutMs,expiresAtMs:n.expiresAtMs,widget:n.widget},n.retainResponse,n.savedEnvironmentConfig,n.threadAccess,n.environmentDraftReplacement,n.persistentSideConversation);t.trace==null?await r():await l.rn({attributes:{"app_server.method":t.method},name:`electron.ipc_request_delivery`,op:`codex.app_server.ipc_request_delivery`,startTimeMs:n.dispatchedAtMs,trace:t.trace},r)}catch(t){if(n.retainResponse){this.sendMessageToView(e,{type:`mcp-request-delivery`,hostId:n.hostId,update:{type:`failed`,delivery:{requestId:n.request.id,method:n.request.method,stage:`not-sent`},message:t instanceof Error?t.message:`Desktop app server request failed`}});break}this.sendAppServerResponseToView(e,n.hostId,n.request.method,{id:n.request.id,error:{code:-32e3,message:t instanceof Error?t.message:`Desktop app server request failed`}},n.request.trace,n.priority)}break}"#;
const CODEX_ASAR_USB_UI_MCP_DISCOVERY_REPLACEMENT: &[u8] = br#"case`mcp-request`:{let a=n.request,c=n.hostId;Jq().debug(`app_server.bridge_received`,{safe:{messageType:`mcp-request`,requestId:String(a.id),method:a.method,originWebcontentsId:e.id,originHostId:c},sensitive:{}});let t=a;if(i.zi(c)){let r=Sb.send(a);if(r.type===`response`){this.sendAppServerResponseToView(e,c,a.method,r.response,a.trace,n.priority);break}t=r.request}try{let r=async()=>{let i=this.getAppServerConnection(c);t.method===`mcpServerStatus/list`&&await Js(i);return i.handleClientRequest(new Cq(e,this.chunkedMessageSender),t,{coalesce:n.coalesce,priority:n.priority,source:n.source,timeoutMs:n.timeoutMs,expiresAtMs:n.expiresAtMs,widget:n.widget},n.retainResponse,n.savedEnvironmentConfig,n.threadAccess,n.environmentDraftReplacement,n.persistentSideConversation)};t.trace==null?await r():await l.rn({attributes:{"app_server.method":t.method},name:`electron.ipc_request_delivery`,op:`codex.app_server.ipc_request_delivery`,startTimeMs:n.dispatchedAtMs,trace:t.trace},r)}catch(t){if(n.retainResponse){this.sendMessageToView(e,{type:`mcp-request-delivery`,hostId:c,update:{type:`failed`,delivery:{requestId:a.id,method:a.method,stage:`not-sent`},message:t instanceof Error?t.message:`Desktop app server request failed`}});break}this.sendAppServerResponseToView(e,c,a.method,{id:a.id,error:{code:-32e3,message:t instanceof Error?t.message:`Desktop app server request failed`}},a.trace,n.priority)}break}"#;
const CODEX_ASAR_USB_MCP_DISCOVERY_SYNC_CALL: &[u8] = br#"async sendRequest(e,t,n){return await this.send(this.createRequest(e,t,n?.trace),n,!1,e===`thread/start`||e===`thread/startAeon`||e===`thread/fork`||e===`turn/start`||e===`turn/steer`||e===`plugin/uninstall`)}async sendAppServerExtensionRequest(e,t,n){return await this.send(this.createExtensionRequest(e,t,n?.trace),n,!1,!0)}"#;
const CODEX_ASAR_USB_MCP_DISCOVERY_SYNC_REPLACEMENT: &[u8] = br#"async sendRequest(e,t,n){e===`mcpServerStatus/list`&&await Js(this.connection);return this.send(this.createRequest(e,t,n?.trace),n,!1,/^(thread\/(start(Aeon)?|fork)|turn\/(start|steer)|plugin\/uninstall)$/.test(e))}async sendAppServerExtensionRequest(e,t,n){return this.send(this.createExtensionRequest(e,t,n?.trace),n,!1,!0)}"#;
const CODEX_ASAR_USB_DURABLE_LOGIN_CLASSIFY_CALL: &[u8] = br#"function j(e){if(e.startsWith(`Parse Error`))return{code:`restart-required`};let t=A(e);return t==null?e.startsWith(`codex-app-server-version-unsupported:`)?{code:`update-required`,minRequiredVersion:x,currentVersion:e.slice(37)}:{code:`connection-failed`,message:e}:{code:`restart-required`,currentVersion:t.currentVersion,installedVersion:t.installedVersion}}"#;
const CODEX_ASAR_USB_DURABLE_LOGIN_CLASSIFY_REPLACEMENT: &[u8] = br#"function j(e){let t=A(e);return e===`Sign in to ChatGPT to start a durable thread.`?{code:`login-required`}:e.startsWith(`Parse Error`)?{code:`restart-required`}:t?{code:`restart-required`,...t}:e.startsWith(S)?{code:`update-required`,minRequiredVersion:x,currentVersion:e.slice(37)}:{code:`connection-failed`,message:e}}"#;
const CODEX_ASAR_USB_DURABLE_LOGIN_RECONNECT_CALL: &[u8] = br#"scheduleReconnect(){let e={unsupportedTransport:!this.options.transport.supportsReconnect(),timerAlreadyScheduled:this.reconnectTimer!=null,initializationInFlight:this.initializingPromise!=null,disposed:this.disposed,appQuitting:this.isAppQuitting};if(e.unsupportedTransport||e.timerAlreadyScheduled||e.initializationInFlight||e.disposed||e.appQuitting){this.logger.trace(`Reconnect scheduling skipped`,{safe:e,sensitive:{}});return}let t=this.reconnectDelayMs,r=this.reconnectAttempt+1,i=n.Wi(this.options.hostConfig)?zz(this.options.hostId,r):0,a=Bz(t,i);this.reconnectDelayMs=Math.min(this.reconnectDelayMs*2,Lz),this.logger.info(`app_server_connection.reconnect_scheduled`,{safe:{reconnectAttempt:r,baseDelayMs:t,delayMs:a,jitterMs:i,nextDelayMs:this.reconnectDelayMs,hostId:this.options.hostId},sensitive:{}}),this.scheduledReconnect=V(),this.wasNetworkOfflineDuringReconnect=!this.isOnline(),this.reconnectTimer=setTimeout(()=>{this.startScheduledReconnect(r,`timer`)},a),this.startNetworkOnlineReconnectTimer(r,i)}"#;
const CODEX_ASAR_USB_DURABLE_LOGIN_RECONNECT_REPLACEMENT: &[u8] = br#"scheduleReconnect(){let e={loginRequired:this.connectionError?.code===`login-required`,unsupportedTransport:!this.options.transport.supportsReconnect(),timerAlreadyScheduled:this.reconnectTimer!=null,initializationInFlight:this.initializingPromise!=null,disposed:this.disposed,appQuitting:this.isAppQuitting};if(Object.values(e).some(Boolean)){this.logger.trace(`Reconnect scheduling skipped`,{safe:e,sensitive:{}});return}let t=this.reconnectDelayMs,r=this.reconnectAttempt+1,i=n.Wi(this.options.hostConfig)?zz(this.options.hostId,r):0,a=Bz(t,i);this.reconnectDelayMs=Math.min(this.reconnectDelayMs*2,Lz),this.logger.info(`app_server_connection.reconnect_scheduled`,{safe:{reconnectAttempt:r,baseDelayMs:t,delayMs:a,jitterMs:i,nextDelayMs:this.reconnectDelayMs,hostId:this.options.hostId},sensitive:{}}),this.scheduledReconnect=V(),this.wasNetworkOfflineDuringReconnect=!this.isOnline(),this.reconnectTimer=setTimeout(()=>{this.startScheduledReconnect(r,`timer`)},a),this.startNetworkOnlineReconnectTimer(r,i)}"#;

// Only explicit IAB visibility commands await the existing renderer-state
// completion queue; pending intent is not a rendered-state acknowledgement.
// Explicit shows still select the requested panel/route when cached bounds exist.
// Internal presentation/get and background page opens stay unchanged. One pair
// upgrades the exact previously published visibility patch in the same span.
const CODEX_ASAR_USB_IAB_VISIBILITY_PATCHES: &[(&[u8], &[u8], &str)] = &[
    (br#"function fje({browserTabId:e,host:t}){return{[fG]:n=>{let r=pG.parse(n);return t.setBrowserVisibleForBrowserUse(r.visible,e),mG.parse({})},[sG]:n=>(cG.parse(n),lG.parse({visible:t.isBrowserVisibleForBrowserUse(e)})),[CG]:n=>{let r=wG.parse(n);t.setViewportForBrowserUse({width:r.width,height:r.height},e);let i=t.waitForPendingDebuggerSync?.(e);return i==null?TG.parse({}):i.then(()=>TG.parse({}))},[vG]:n=>{yG.parse(n),t.setViewportForBrowserUse(null,e);let r=t.waitForPendingDebuggerSync?.(e);return r==null?bG.parse({}):r.then(()=>bG.parse({}))}}}"#, br#"function fje({browserTabId:e,host:t}){return{[fG]:async n=>{let r=pG.parse(n);return await t.setBrowserVisibleForBrowserUse(r.visible,e,!0),mG.parse({})},[sG]:n=>(cG.parse(n),lG.parse({visible:t.isBrowserVisibleForBrowserUse(e)})),[CG]:n=>{let r=wG.parse(n);t.setViewportForBrowserUse({width:r.width,height:r.height},e);return t.waitForPendingDebuggerSync?.(e)?.then(()=>TG.parse({}))??TG.parse({})},[vG]:n=>{yG.parse(n),t.setViewportForBrowserUse(null,e);return t.waitForPendingDebuggerSync?.(e)?.then(()=>bG.parse({}))??bG.parse({})}}}"#, "iab-visibility-command-await"),
    (br#"let n=this.openingPagePromisesByBrowserTabId.get(t)??null;if(n!=null)return n;let r=this.registry.getDelegate().openPageForBrowserUse(this.route,{browserTabId:t,createPanelTab:e.createPanelTab,startingUrl:e.startingUrl}).catch(e=>{this.setBrowserUseActive(!1,t);let n=this.getTabsForBrowserUse().find(e=>e.browserTabId===t);throw n?.lifetime===`persistent`?n.sessionControlled&&this.releasePageForBrowserUse(t):this.closePageForBrowserUse(t),e}).finally(()=>{this.openingPagePromisesByBrowserTabId.delete(t)});this.openingPagePromisesByBrowserTabId.set(t,r);let i=await r;return QG().info(`IAB_LIFECYCLE host opened page`,{safe:{conversationId:this.conversationId,pageKey:i.pageKey,routeKey:this.routeKey,webContentsId:i.webContents.id,windowId:this.windowId},sensitive:{}}),i}setBrowserVisibleForBrowserUse(e,t){if(this.registry.isSubagentBrowserUseRoute(this.route))throw Error(`IAB visibility is not supported in a subagent thread`);e&&this.setBrowserUseActive(!0,t),this.registry.getDelegate().setBrowserVisibleForBrowserUse(this.route,e,t)}"#, br#"let n=this.openingPagePromisesByBrowserTabId.get(t);if(n)return n;let r=this.registry.getDelegate().openPageForBrowserUse(this.route,{browserTabId:t,createPanelTab:e.createPanelTab,startingUrl:e.startingUrl}).catch(e=>{this.setBrowserUseActive(!1,t);let n=this.getTabsForBrowserUse().find(e=>e.browserTabId===t);throw n?.lifetime===`persistent`?n.sessionControlled&&this.releasePageForBrowserUse(t):this.closePageForBrowserUse(t),e}).finally(()=>{this.openingPagePromisesByBrowserTabId.delete(t)});this.openingPagePromisesByBrowserTabId.set(t,r);let i=await r;return QG().info(`IAB_LIFECYCLE host opened page`,{safe:{conversationId:this.conversationId,pageKey:i.pageKey,routeKey:this.routeKey,webContentsId:i.webContents.id,windowId:this.windowId},sensitive:{}}),i}setBrowserVisibleForBrowserUse(e,t,n){if(this.registry.isSubagentBrowserUseRoute(this.route))throw Error(`IAB visibility is not supported in a subagent thread`);return e&&this.setBrowserUseActive(!0,t),this.registry.getDelegate().setBrowserVisibleForBrowserUse(this.route,e,t,n)}"#, "iab-visibility-host-return"),
    (br#"setBrowserVisibleForBrowserUse:(e,t,n)=>CNe(this.actions,e,t,n)"#, br#"setBrowserVisibleForBrowserUse:(...e)=>CNe(this.actions,...e)"#, "iab-visibility-forward-wait-flag"),
    (br#"cMe=class{recordDebugEvent;requests=new Set;constructor(e=()=>void 0){this.recordDebugEvent=e}getDebugSnapshot(){return Array.from(this.requests).map(e=>({activeBrowserTabId:null,activeConversationId:null,browserTabId:e.browserTabId,conversationId:e.conversationId,guestWebContentsId:null,hasPage:null,ownerWebContentsId:e.owner.id,ownerRoutePath:null,pendingAttachCount:null,pendingBrowserUsePanelOpen:null,routeActive:null,windowId:null}))}waitForOpen(e,t,n){return new Promise((r,i)=>{let a={browserTabId:n,conversationId:t,owner:e,reject:i,resolve:r,timer:setTimeout(()=>{let r=Error(`Timed out waiting for the Browser webview to attach for this browser-use page`);this.recordDebugEvent({browserTabId:n,conversationId:t,guestWebContentsId:null,kind:`browser-open-wait-timeout`,message:`Timed out waiting for Browser webview attach`,ownerWebContentsId:e.id,pageKey:null,windowId:null}),uK().warning(`IAB_LIFECYCLE browser use open wait timed out`,{safe:{conversationId:t,ownerWebContentsId:e.id},sensitive:{}}),this.reject(a,r)},sMe)};a.timer.unref(),this.requests.add(a),uK().info(`IAB_LIFECYCLE browser use open wait started`,{safe:{browserTabId:n,conversationId:t,ownerWebContentsId:e.id},sensitive:{}}),this.recordDebugEvent({browserTabId:n,conversationId:t,guestWebContentsId:null,kind:`browser-open-wait-started`,message:`Waiting for Browser webview attach`,ownerWebContentsId:e.id,pageKey:null,windowId:null})})}resolveForWindow(e,t){let n=Array.from(this.requests).filter(t=>t.owner.id===e.owner.id);for(let e of n){let n=t(e);n!=null&&this.resolve(e,n)}}rejectForOwner(e,t){for(let n of Array.from(this.requests))n.owner.id===e.id&&this.reject(n,t)}rejectForRoute({browserTabId:e,conversationId:t,error:n,owner:r}){for(let i of Array.from(this.requests))i.owner.id===r.id&&i.conversationId===t&&i.browserTabId===e&&this.reject(i,n)}resolve(e,t){uK().info(`IAB_LIFECYCLE browser use open wait resolved`,{safe:{browserTabId:t.browserTabId,conversationId:e.conversationId,guestWebContentsId:t.webContents.id,ownerWebContentsId:e.owner.id,pageKey:t.pageKey},sensitive:{}}),this.recordDebugEvent({browserTabId:t.browserTabId,conversationId:e.conversationId,guestWebContentsId:t.webContents.id,kind:`browser-open-wait-resolved`,message:`Resolved Browser webview attach wait`,ownerWebContentsId:e.owner.id,pageKey:t.pageKey,windowId:null}),this.requests.delete(e),clearTimeout(e.timer),e.resolve(t)}reject(e,t){this.recordDebugEvent({browserTabId:e.browserTabId,conversationId:e.conversationId,details:[{label:`errorMessage`,value:t.message}],guestWebContentsId:null,kind:`browser-open-wait-rejected`,message:`Rejected Browser webview attach wait`,ownerWebContentsId:e.owner.id,pageKey:null,windowId:null}),uK().warning(`IAB_LIFECYCLE browser use open wait rejected`,{safe:{conversationId:e.conversationId,errorMessage:t.message,ownerWebContentsId:e.owner.id},sensitive:{}}),this.requests.delete(e),clearTimeout(e.timer),e.reject(t)}},dK=p.a(`browser-sidebar-manager`)"#, br#"cMe=class{recordDebugEvent;requests=new Set;constructor(e=()=>{}){this.recordDebugEvent=e}getDebugSnapshot(){return [...this.requests].map(e=>({activeBrowserTabId:null,activeConversationId:null,browserTabId:e.browserTabId,conversationId:e.conversationId,guestWebContentsId:null,hasPage:null,ownerWebContentsId:e.owner.id,ownerRoutePath:null,pendingAttachCount:null,pendingBrowserUsePanelOpen:null,routeActive:null,windowId:null}))}waitForOpen(e,t,n,o){return new Promise((r,i)=>{let a={ready:o,browserTabId:n,conversationId:t,owner:e,reject:i,resolve:r,timer:setTimeout(()=>{let r=Error(`Timed out waiting for the Browser webview to attach for this browser-use page`);this.recordDebugEvent({browserTabId:n,conversationId:t,guestWebContentsId:null,kind:`browser-open-wait-timeout`,message:`Timed out waiting for Browser webview attach`,ownerWebContentsId:e.id,pageKey:null,windowId:null}),uK().warning(`IAB_LIFECYCLE browser use open wait timed out`,{safe:{conversationId:t,ownerWebContentsId:e.id},sensitive:{}}),this.reject(a,r)},sMe)};a.timer.unref(),this.requests.add(a),uK().info(`IAB_LIFECYCLE browser use open wait started`,{safe:{browserTabId:n,conversationId:t,ownerWebContentsId:e.id},sensitive:{}}),this.recordDebugEvent({browserTabId:n,conversationId:t,guestWebContentsId:null,kind:`browser-open-wait-started`,message:`Waiting for Browser webview attach`,ownerWebContentsId:e.id,pageKey:null,windowId:null})})}resolveForWindow(e,t){let n=[...this.requests].filter(t=>t.owner.id===e.owner.id);for(let e of n){let n=t(e);n!=null&&e.ready?.()!==!1&&this.resolve(e,n)}}rejectForOwner(e,t){for(let n of [...this.requests])n.owner.id===e.id&&this.reject(n,t)}rejectForRoute({browserTabId:e,conversationId:t,error:n,owner:r}){for(let i of [...this.requests])i.owner.id===r.id&&i.conversationId===t&&i.browserTabId===e&&this.reject(i,n)}resolve(e,t){uK().info(`IAB_LIFECYCLE browser use open wait resolved`,{safe:{browserTabId:t.browserTabId,conversationId:e.conversationId,guestWebContentsId:t.webContents.id,ownerWebContentsId:e.owner.id,pageKey:t.pageKey},sensitive:{}}),this.recordDebugEvent({browserTabId:t.browserTabId,conversationId:e.conversationId,guestWebContentsId:t.webContents.id,kind:`browser-open-wait-resolved`,message:`Resolved Browser webview attach wait`,ownerWebContentsId:e.owner.id,pageKey:t.pageKey,windowId:null}),this.requests.delete(e),clearTimeout(e.timer),e.resolve(t)}reject(e,t){this.recordDebugEvent({browserTabId:e.browserTabId,conversationId:e.conversationId,details:[{label:`errorMessage`,value:t.message}],guestWebContentsId:null,kind:`browser-open-wait-rejected`,message:`Rejected Browser webview attach wait`,ownerWebContentsId:e.owner.id,pageKey:null,windowId:null}),uK().warning(`IAB_LIFECYCLE browser use open wait rejected`,{safe:{conversationId:e.conversationId,errorMessage:t.message,ownerWebContentsId:e.owner.id},sensitive:{}}),this.requests.delete(e),clearTimeout(e.timer),e.reject(t)}},dK=p.a(`browser-sidebar-manager`)"#, "iab-visibility-existing-waiter"),
    (br#"function CNe(e,t,n,r){let{conversationId:i,windowId:a}=t,o=e.getPageWindowState({conversationId:i,windowId:a},r);if(o==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility`,{safe:{conversationId:i,windowId:a},sensitive:{}}),Error(`ChatGPT browser window ${a} is no longer available for browser session ${i}`);let s=oK(o,i,r);if(s==null){if(n)throw Error(`A browser tab id is required to show the browser`);return}let c=e.getThreadStateForWindow(o,i,s);if(!n){let e=c?.page?.view.webContents;e!=null&&!e.isDestroyed()&&e.closeExtensionActionContextMenu()}if(o.tabSourceWindow!=null){n?o.window.show():o.window.hide();return}if(n){e.ensureThreadStateForWindow(o,i,s,{isBrowserUseTab:!0}),ENe(e,o,i,s);return}c!=null&&(c.pendingBrowserUsePanelOpen=!1,c.hasPendingBrowserUseVisibilityRequest=!1,c.presented=!1,c.visible=!1,c.bounds=null,e.updateThreadSessionState(c)),e.windowManager.sendMessageToWebContents(o.owner,{type:`browser-sidebar-clear-pending-panel-open`,browserTabId:s,conversationId:i,reason:`hide`}),o.activeConversationId===i&&o.activeBrowserTabId===s&&e.windowManager.sendMessageToWebContents(o.owner,{type:`toggle-browser-panel`,browserTabId:s,open:!1,source:`browser_use`})}function wNe(e,{conversationId:t,windowId:n},r){let i=e.getPageWindowState({conversationId:t,windowId:n},r);if(i==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility read`,{safe:{conversationId:t,windowId:n},sensitive:{}}),Error(`ChatGPT browser window ${n} is no longer available for browser session ${t}`);let a=oK(i,t,r);if(a==null)return!1;let o=e.getThreadStateForWindow(i,t,a)??null;return(i.tabSourceWindow==null||i.window.isVisible())&&i.activeConversationId===t&&i.activeBrowserTabId===a&&(o?.hasPendingBrowserUseVisibilityRequest===!0||o?.visible===!0&&o.bounds!=null)}"#, br#"function CNe(e,t,n,r,l){let{conversationId:i,windowId:a}=t,o=e.getPageWindowState(t,r);if(o==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility`,{safe:{conversationId:i,windowId:a},sensitive:{}}),Error(`ChatGPT browser window ${a} is no longer available for browser session ${i}`);let s=oK(o,i,r);if(s==null){if(n)throw Error(`A browser tab id is required to show the browser`);return}let c=e.getThreadStateForWindow(o,i,s),d=!n&&c?.page?.view.webContents;d&&!d.isDestroyed()&&d.closeExtensionActionContextMenu();if(o.tabSourceWindow!=null)return o.window[n?`show`:`hide`]();if(n){e.ensureThreadStateForWindow(o,i,s,{isBrowserUseTab:!0}),ENe(e,o,i,s,l);return l&&(wNe(e,t,s,!0)||e.browserUseOpenRequests.waitForOpen(o.owner,i,s,()=>wNe(e,t,s,!0)))}c&&(c.pendingBrowserUsePanelOpen=c.hasPendingBrowserUseVisibilityRequest=c.presented=c.visible=!1,c.bounds=null,e.updateThreadSessionState(c)),e.windowManager.sendMessageToWebContents(o.owner,{type:`browser-sidebar-clear-pending-panel-open`,browserTabId:s,conversationId:i,reason:`hide`}),o.activeConversationId===i&&o.activeBrowserTabId===s&&e.windowManager.sendMessageToWebContents(o.owner,{type:`toggle-browser-panel`,browserTabId:s,open:!1,source:`browser_use`})}function wNe(e,o,r,l){let{conversationId:t,windowId:n}=o,i=e.getPageWindowState(o,r);if(i==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility read`,{safe:{conversationId:t,windowId:n},sensitive:{}}),Error(`ChatGPT browser window ${n} is no longer available for browser session ${t}`);let a=oK(i,t,r);if(a==null)return!1;o=e.getThreadStateForWindow(i,t,a);return(i.tabSourceWindow==null||i.window.isVisible())&&i.activeConversationId===t&&i.activeBrowserTabId===a&&(!l&&o?.hasPendingBrowserUseVisibilityRequest===!0||o?.visible===!0&&o.bounds!=null)}"#, "iab-visibility-wait-for-state"),
    (br#"function CNe(e,t,n,r,l){let{conversationId:i,windowId:a}=t,o=e.getPageWindowState(t,r);if(o==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility`,{safe:{conversationId:i,windowId:a},sensitive:{}}),Error(`ChatGPT browser window ${a} is no longer available for browser session ${i}`);let s=oK(o,i,r);if(s==null){if(n)throw Error(`A browser tab id is required to show the browser`);return}let c=e.getThreadStateForWindow(o,i,s);if(!n){let e=c?.page?.view.webContents;e&&!e.isDestroyed()&&e.closeExtensionActionContextMenu()}if(o.tabSourceWindow!=null){n?o.window.show():o.window.hide();return}if(n){e.ensureThreadStateForWindow(o,i,s,{isBrowserUseTab:!0}),ENe(e,o,i,s);return l&&(wNe(e,t,s)||e.browserUseOpenRequests.waitForOpen(o.owner,i,s,()=>wNe(e,t,s)))}c&&(c.pendingBrowserUsePanelOpen=c.hasPendingBrowserUseVisibilityRequest=c.presented=c.visible=!1,c.bounds=null,e.updateThreadSessionState(c)),e.windowManager.sendMessageToWebContents(o.owner,{type:`browser-sidebar-clear-pending-panel-open`,browserTabId:s,conversationId:i,reason:`hide`}),o.activeConversationId===i&&o.activeBrowserTabId===s&&e.windowManager.sendMessageToWebContents(o.owner,{type:`toggle-browser-panel`,browserTabId:s,open:!1,source:`browser_use`})}function wNe(e,o,r){let{conversationId:t,windowId:n}=o,i=e.getPageWindowState(o,r);if(i==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility read`,{safe:{conversationId:t,windowId:n},sensitive:{}}),Error(`ChatGPT browser window ${n} is no longer available for browser session ${t}`);let a=oK(i,t,r);if(a==null)return!1;o=e.getThreadStateForWindow(i,t,a);return(i.tabSourceWindow==null||i.window.isVisible())&&i.activeConversationId===t&&i.activeBrowserTabId===a&&(o?.hasPendingBrowserUseVisibilityRequest===!0||o?.visible===!0&&o.bounds!=null)}"#, br#"function CNe(e,t,n,r,l){let{conversationId:i,windowId:a}=t,o=e.getPageWindowState(t,r);if(o==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility`,{safe:{conversationId:i,windowId:a},sensitive:{}}),Error(`ChatGPT browser window ${a} is no longer available for browser session ${i}`);let s=oK(o,i,r);if(s==null){if(n)throw Error(`A browser tab id is required to show the browser`);return}let c=e.getThreadStateForWindow(o,i,s),d=!n&&c?.page?.view.webContents;d&&!d.isDestroyed()&&d.closeExtensionActionContextMenu();if(o.tabSourceWindow!=null)return o.window[n?`show`:`hide`]();if(n){e.ensureThreadStateForWindow(o,i,s,{isBrowserUseTab:!0}),ENe(e,o,i,s,l);return l&&(wNe(e,t,s,!0)||e.browserUseOpenRequests.waitForOpen(o.owner,i,s,()=>wNe(e,t,s,!0)))}c&&(c.pendingBrowserUsePanelOpen=c.hasPendingBrowserUseVisibilityRequest=c.presented=c.visible=!1,c.bounds=null,e.updateThreadSessionState(c)),e.windowManager.sendMessageToWebContents(o.owner,{type:`browser-sidebar-clear-pending-panel-open`,browserTabId:s,conversationId:i,reason:`hide`}),o.activeConversationId===i&&o.activeBrowserTabId===s&&e.windowManager.sendMessageToWebContents(o.owner,{type:`toggle-browser-panel`,browserTabId:s,open:!1,source:`browser_use`})}function wNe(e,o,r,l){let{conversationId:t,windowId:n}=o,i=e.getPageWindowState(o,r);if(i==null)throw QK().warning(`IAB_LIFECYCLE browser use route window missing for browser visibility read`,{safe:{conversationId:t,windowId:n},sensitive:{}}),Error(`ChatGPT browser window ${n} is no longer available for browser session ${t}`);let a=oK(i,t,r);if(a==null)return!1;o=e.getThreadStateForWindow(i,t,a);return(i.tabSourceWindow==null||i.window.isVisible())&&i.activeConversationId===t&&i.activeBrowserTabId===a&&(!l&&o?.hasPendingBrowserUseVisibilityRequest===!0||o?.visible===!0&&o.bounds!=null)}"#, "iab-visibility-confirm-rendered-state"),
    (br#"function ENe(e,t,n,r){if(t.activeConversationId!==n){iq(e,t,n,r);return}let i=e.getThreadStateForWindow(t,n,r)??null;(i?.visible!==!0||i.bounds==null)&&(i!=null&&(i.pendingBrowserUsePanelOpen=!1,i.hasPendingBrowserUseVisibilityRequest=!0),e.windowManager.sendMessageToWebContents(t.owner,{type:`toggle-browser-panel`,open:!0,browserTabId:r,conversationId:n,source:`browser_use`,initiator:`browser_use`}))}"#, br#"function ENe(e,t,n,r,a){let i;a&&t.window.show(),t.activeConversationId!==n?iq(e,t,n,r,a):(i=e.getThreadStateForWindow(t,n,r),(a||i?.visible!==!0||i.bounds==null)&&(i&&(i.pendingBrowserUsePanelOpen=!1,i.hasPendingBrowserUseVisibilityRequest=!0),e.windowManager.sendMessageToWebContents(t.owner,{type:`toggle-browser-panel`,open:!0,browserTabId:r,conversationId:n,source:a=`browser_use`,initiator:a})))}"#, "iab-visibility-explicit-panel-selection"),
    // Explicit browser-use show must reveal the owning ordinary window. The
    // second shape upgrades the fixed-width helper shipped in earlier USB packages.
    (br#"function ENe(e,t,n,r,a){if(t.activeConversationId!==n)return iq(e,t,n,r,a);let i=e.getThreadStateForWindow(t,n,r);(a||i?.visible!==!0||i.bounds==null)&&(i&&(i.pendingBrowserUsePanelOpen=!1,i.hasPendingBrowserUseVisibilityRequest=!0),e.windowManager.sendMessageToWebContents(t.owner,{type:`toggle-browser-panel`,open:!0,browserTabId:r,conversationId:n,source:`browser_use`,initiator:`browser_use`}))}      "#, br#"function ENe(e,t,n,r,a){let i;a&&t.window.show(),t.activeConversationId!==n?iq(e,t,n,r,a):(i=e.getThreadStateForWindow(t,n,r),(a||i?.visible!==!0||i.bounds==null)&&(i&&(i.pendingBrowserUsePanelOpen=!1,i.hasPendingBrowserUseVisibilityRequest=!0),e.windowManager.sendMessageToWebContents(t.owner,{type:`toggle-browser-panel`,open:!0,browserTabId:r,conversationId:n,source:a=`browser_use`,initiator:a})))}"#, "iab-visibility-show-owner-window"),
    (br#"function iq(e,t,n,r){let i=e.getThreadStateForWindow(t,n,r)??null;(i?.visible!==!0||i.bounds==null)&&(i!=null&&(i.pendingBrowserUsePanelOpen=!1,i.hasPendingBrowserUseVisibilityRequest=t.activeConversationId===n),e.windowManager.sendMessageToWebContents(t.owner,{type:`browser-sidebar-open-panel-without-animation`,conversationId:n,browserTabId:r,source:`browser_use`,initiator:`browser_use`}))}"#, br#"function iq(e,t,n,r,a){let i=e.getThreadStateForWindow(t,n,r);(a||i?.visible!==!0||i.bounds==null)&&(i&&(i.pendingBrowserUsePanelOpen=!1,i.hasPendingBrowserUseVisibilityRequest=t.activeConversationId===n),e.windowManager.sendMessageToWebContents(t.owner,{type:`browser-sidebar-open-panel-without-animation`,conversationId:n,browserTabId:r,source:`browser_use`,initiator:`browser_use`}))}"#, "iab-visibility-explicit-route-selection"),
];

// Keep this replacement no wider than the pinned renderer function. It gates
// only the automatic `/work` mount effect for the managed local 404token
// endpoint when the USB manager has explicitly prepared COMMANDS mode.
const CODEX_ASAR_WORK_ROUTE_MODE_CALL: &[u8] = br#"function aIl(){let e=(0,p8.c)(9),t=E(J),n=Z(c_),r=Z(ly),i=Z(eYt),[a,o]=(0,m8.useState)(!1),s,c;e[0]!==a||e[1]!==i||e[2]!==t||e[3]!==n.status||e[4]!==r?(s=()=>{if(a||n.status===`loading`)return;n.status===`allowed`&&(r?i!==`work`&&dy(t,`work`):KJt(t,`work`));let e=!0;return queueMicrotask(()=>{e&&o(!0)}),()=>{e=!1}},c=[a,i,t,n.status,r],e[0]=a,e[1]=i,e[2]=t,e[3]=n.status,e[4]=r,e[5]=s,e[6]=c):(s=e[5],c=e[6]),(0,m8.useEffect)(s,c);let l;return e[7]===a?l=e[8]:(l=a?(0,h8.jsx)(iIl,{}):null,e[7]=a,e[8]=l),l}"#;
const CODEX_ASAR_WORK_ROUTE_MODE_REPLACEMENT: &[u8] = br#"function aIl(){let e=E(J),t=Z(c_),s=t.status,n=Z(ly),r=Z(eYt),u=Z(xh({hostId:Do,cwd:null,failClosed:!0})),c=u.data?.config,p=c&&Xm(c),b=p?.model_providers?.[p.model_provider]?.base_url,v=URL.parse(b)?.href.replace(/\/+$/,'')===`https://404token.xyz/v1`&&c.desktop?.conversationDetailMode===`STEPS_COMMANDS`,[i,a]=m8.useState(!1);return m8.useEffect(()=>{if(i||s===`loading`||s===`allowed`&&u.isLoading)return;s===`allowed`&&(n?r!==`work`&&dy(e,`work`):v||KJt(e,`work`));a(!0)},[r,s,n,u]),i&&h8.jsx(iIl,{})}"#;
const CODEX_ASAR_ONBOARDING_DETAIL_MODE_CALL: &[u8] = br#"function zc(e){return e===`non_coding`?{threadDetailLevel:ii,fontSizes:{sans:Vc,code:Hc},showFullAccessInComposer:!1}:{threadDetailLevel:Yr,fontSizes:null,showFullAccessInComposer:!0}}"#;
const CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT: &[u8] = br#"function zc(e){return e===`non_coding`?{threadDetailLevel:Yr,fontSizes:{sans:Vc,code:Hc},showFullAccessInComposer:!1}:{threadDetailLevel:Yr,fontSizes:null,showFullAccessInComposer:!0}}"#;
// Temporary USB gate-source diagnosis at the existing feature publication log.
const CODEX_ASAR_USB_GATE_DIAGNOSTIC_LOG_CALL: &[u8] = br#"iu.info(`browser_use_availability_resolved`,{safe:{available:_e.available,platform:fe?.osName??`unknown`,reason:_e.reason,release:fe?.version??`unknown`},sensitive:{browserPane:ee}})"#;
const CODEX_ASAR_USB_GATE_DIAGNOSTIC_LOG_REPLACEMENT: &[u8] = br#"iu.info(`usb_gate_v1`,{safe:{s:h.loadingStatus,g:[410262010,410065390,1506311413].map(e=>{let t=h.getFeatureGate(``+e,{disableExposureLog:!0});return[e,t.value,t.details.reason]})}})"#;

// Temporary SDK stage observations for the pinned USB renderer. The marker
// shared callback has no renderer bindings; the renderer writer selects the
// default client. Both SDK copies retain their original telemetry queue.
const CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_CALL: &[u8] = br#"_markInitProcessEnd:(e,t,n)=>{c(e,o(Object.assign(Object.assign({},t),{syncType:n}),i,`initialize`,`process`))},_clearMarkers:e=>{n.delete(e)},_formatError(e){if(e&&typeof e==`object`)return(0,t._getErrorDetails)(e)},_getDiagnosticsData(t,n,r,i,a){let o=(typeof navigator<`u`?navigator:null)?.onLine;return Object.assign(Object.assign({success:t?.ok===!0&&i===void 0&&a==null,statusCode:a?a.responseStatus??void 0:t?.status,sdkRegion:(t?.headers)?.get(`x-statsig-region`),isDelta:r.includes(`"is_delta":true`)===!0||void 0,attempt:n},typeof o==`boolean`?{hasInternet:o}:{}),{error:a?.errorDetails??e.Diagnostics._formatError(i)})},_enqueueDiagnosticsEvent(t,n,r,i,a){let o=e.Diagnostics._getMarkers(r);if(o==null||o.length<=0)return-1;let c=o[o.length-1].timestamp-o[0].timestamp;e.Diagnostics._clearMarkers(r);let l=s(t,{context:a===`initialize`?`initialize`:`update_user`,syncType:a,markers:o.slice(),statsigOptions:i});return n.enqueue(l),c}};function o(e,t,n,r){return Object.assign({key:n,action:t,step:r,timestamp:Date.now()},e)}function s(e,t){return{eventName:a,user:e,value:null,metadata:t,time:Date.now()}}function c(e,t){let r=n.get(e)??[];r.push(t),n.set(e,r)}}"#;
const CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_REPLACEMENT: &[u8] = br#"_markInitProcessEnd:(e,t,n)=>{c(e,o({...t,syncType:n},i,`initialize`,`process`))},_clearMarkers:e=>{n.delete(e)},_formatError(e){if(e&&typeof e==`object`)return(0,t._getErrorDetails)(e)},_getDiagnosticsData(t,n,r,i,a){let o=(typeof navigator<`u`?navigator:null)?.onLine;return{success:t?.ok===!0&&i===void 0&&a==null,statusCode:a?a.responseStatus??void 0:t?.status,sdkRegion:t?.headers?.get(`x-statsig-region`),isDelta:r.includes(`"is_delta":true`)||void 0,attempt:n,...typeof o==`boolean`?{hasInternet:o}:{},error:a?.errorDetails??e.Diagnostics._formatError(i)}},_enqueueDiagnosticsEvent(t,n,r,i,a){let o=e.Diagnostics._getMarkers(r);if(!o?.length)return-1;let c=o[o.length-1].timestamp-o[0].timestamp;e.Diagnostics._clearMarkers(r);return n.enqueue(s(t,{context:a===`initialize`?a:`update_user`,syncType:a,markers:o.slice(),statsigOptions:i})),c}};function o(e,t,n,r){return{key:n,action:t,step:r,timestamp:Date.now(),...e}}function s(e,t){return{eventName:a,user:e,value:null,metadata:t,time:Date.now()}}function c(e,t){let r=n.get(e)??[];r.push(t),n.set(e,r),globalThis.__usbDiag?.(e,[t.action,t.step,t.syncType,t.timestamp,t.statusCode,t.success],t.error)}}"#;
// Exact repair for installed v2 diagnostics, also visited on portable startup.
const CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_V2_HOOK: &[u8] = b"e===n1l&&globalThis.__usbDiag?.(";
const CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_V3_HOOK: &[u8] = b"globalThis.__usbDiag?.(e,";
const CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_V2: &[u8] = br#"globalThis.__usbDiag=(v,e)=>iu.info(`usb_init_v2`,{safe:{v:[...v,e?.name,e?.code]}}),__usbDiag([])"#;
const CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_CALL: &[u8] = br#"iu.info(`[statsig-refresh-diagnostics] React root render requested`,{safe:{windowType:`electron`}})"#;
const CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_REPLACEMENT: &[u8] = br#"globalThis.__usbDiag=(k,v,e)=>k===n1l&&iu.info(`usb_init_v3`,{safe:{v:[...v,e?.name,e?.code]}})"#;

// An empty initial store cannot recover base-only gates from live overlays.
// Reuse the existing full refresh on the existing polling cadence; populated
// stores continue using live refresh. Both branches reuse SDK network policy.
const CODEX_ASAR_USB_EMPTY_INIT_REFRESH_CALL: &[u8] = br#"_refreshLiveValuesAsyncImpl(){return t(this,void 0,void 0,function*(){let e=this._user,t=this._store.getValues(),n=this._store.getLiveCursor(),r=yield this._network.fetchLiveEvaluations(this._sdkKey,e,n.sinceTime,n.previousDerivedFields,`low`,n.fullChecksum);if(e===this._user&&t===this._store.getValues()&&this.loadingStatus===`Ready`&&r!=null){if(r.hasUpdates!==!0){r.lcut!=null&&this._store.advanceLiveCursor(r.lcut);return}this._store.setLiveValues(r.values,Date.now())&&this._setStatus(`Ready`,null)}})}"#;
const CODEX_ASAR_USB_EMPTY_INIT_REFRESH_REPLACEMENT: &[u8] = br#"async _refreshLiveValuesAsyncImpl(){let e=this._user,t=this._store,n=t.getValues();if(n==null)return this._refreshValuesAsyncImpl({priority:`low`});let r=t.getLiveCursor(),i=await this._network.fetchLiveEvaluations(this._sdkKey,e,r.sinceTime,r.previousDerivedFields,`low`,r.fullChecksum);if(e===this._user&&n===t.getValues()&&this.loadingStatus===`Ready`&&i!=null)i.hasUpdates===!0?t.setLiveValues(i.values,Date.now())&&this._setStatus(`Ready`,null):i.lcut!=null&&t.advanceLiveCursor(i.lcut)}"#;

// Codex ships the translated webview bundles, but several desktop releases
// gate loading them behind a remote `enable_i18n` flag whose local fallback is
// false.  The USB build must not depend on that flag being available (the
// machine may be offline), so enable the bundled translations in-place.  Every
// replacement is exactly the same width as the original minified expression;
// this keeps the ASAR offsets valid and avoids rebuilding/re-signing it.
const CODEX_ASAR_I18N_CALLS: &[(&[u8], &[u8])] = &[
    (b"get(`enable_i18n`, false)", b"get(`enable_i18n`, true )"),
    (b"get(`enable_i18n`,false)", b"get(`enable_i18n`,true )"),
    (
        b"get(\"enable_i18n\", false)",
        b"get(\"enable_i18n\", true )",
    ),
    (b"get(\"enable_i18n\",false)", b"get(\"enable_i18n\",true )"),
    (b"get('enable_i18n', false)", b"get('enable_i18n', true )"),
    (b"get('enable_i18n',false)", b"get('enable_i18n',true )"),
    (b"get(`enable_i18n`,!1)", b"get(`enable_i18n`,!0)"),
    (b"get(\"enable_i18n\",!1)", b"get(\"enable_i18n\",!0)"),
    (b"get('enable_i18n',!1)", b"get('enable_i18n',!0)"),
];
fn requests_chinese_codex_locale(locale: Option<&str>) -> bool {
    locale
        .map(str::trim)
        .filter(|locale| !locale.is_empty())
        .is_some_and(|locale| locale.to_ascii_lowercase().starts_with("zh"))
}

/// One read of the archive supplies the compatibility checks and patch locations.
/// Fixed-width writes leave all other locations valid. Re-read only the portion
/// where a write could have changed a match, including matches across its edges.
struct AsarPatchScan<'a> {
    path: &'a Path,
    matcher: AhoCorasick,
    patterns: Vec<&'static [u8]>,
    offsets: Vec<Vec<u64>>,
    overlap: usize,
}

impl<'a> AsarPatchScan<'a> {
    fn read(path: &'a Path, patterns: Vec<&'static [u8]>) -> Result<Self, EngineError> {
        Self::read_ranges(path, patterns, None)
    }

    fn read_ranges(path: &'a Path, mut patterns: Vec<&'static [u8]>, ranges: Option<Vec<Range<u64>>>) -> Result<Self, EngineError> {
        patterns.sort_unstable();
        patterns.dedup();
        let matcher = AhoCorasick::new(&patterns).map_err(|error| {
            EngineError::Msix(format!("prepare Codex ASAR patch search: {error}"))
        })?;
        let overlap = matcher.max_pattern_len().saturating_sub(1);
        let mut file = fs::File::open(path)
            .map_err(|error| io_err("open Codex app.asar for startup compatibility", error))?;
        let mut buf = vec![0; EXTRACTION_COPY_BUFFER_BYTES + overlap];
        let mut offsets = vec![Vec::new(); patterns.len()];
        let ranges = match ranges {
            Some(ranges) => ranges,
            None => vec![0..file.metadata().map_err(|e| io_err("inspect Codex app.asar", e))?.len()],
        };
        for range in ranges {
            file.seek(SeekFrom::Start(range.start)).map_err(|e| io_err("seek Codex patch member", e))?;
            let mut reader = Read::by_ref(&mut file).take(range.end - range.start);
            let mut read_total = range.start;
            let mut carry = 0;
            loop {
                let read = reader
                    .read(&mut buf[carry..])
                    .map_err(|error| io_err("scan Codex app.asar for startup compatibility", error))?;
                if read == 0 {
                    break;
                }
                let populated = carry + read;
                let base = read_total - carry as u64;
                for hit in matcher.find_overlapping_iter(&buf[..populated]) {
                    if hit.end() > carry {
                        offsets[hit.pattern().as_usize()].push(base + hit.start() as u64);
                    }
                }
                read_total += read as u64;
                carry = overlap.min(populated);
                buf.copy_within(populated - carry..populated, 0);
            }
            if read_total != range.end {
                return Err(io_err("read complete Codex patch member", io::ErrorKind::UnexpectedEof));
            }
        }
        Ok(Self {
            path,
            matcher,
            patterns,
            offsets,
            overlap,
        })
    }

    fn offsets(&self, needle: &[u8]) -> &[u64] {
        let pattern = self
            .patterns
            .binary_search(&needle)
            .expect("startup match patterns are registered before reading the archive");
        &self.offsets[pattern]
    }

    fn find(&self, needle: &[u8]) -> Option<u64> {
        self.offsets(needle).first().copied()
    }

    fn patch(&mut self, offset: u64, replacement: &[u8]) -> Result<(), EngineError> {
        patch_asar_bytes_in_place(self.path, offset, replacement)?;
        let end = offset + replacement.len() as u64;
        let start = offset.saturating_sub(self.overlap as u64);
        let mut file = fs::File::open(self.path)
            .map_err(|error| io_err("open patched Codex app.asar", error))?;
        file.seek(SeekFrom::Start(start))
            .map_err(|error| io_err("seek patched Codex app.asar", error))?;
        let mut buf = Vec::new();
        file.take(end - start + self.overlap as u64)
            .read_to_end(&mut buf)
            .map_err(|error| io_err("read patched Codex app.asar range", error))?;
        for (needle, positions) in self.patterns.iter().zip(&mut self.offsets) {
            positions
                .retain(|&position| position >= end || position + needle.len() as u64 <= offset);
        }
        for hit in self.matcher.find_overlapping_iter(&buf) {
            let position = start + hit.start() as u64;
            if position < end && start + hit.end() as u64 > offset {
                let positions = &mut self.offsets[hit.pattern().as_usize()];
                let index = positions.partition_point(|&existing| existing < position);
                positions.insert(index, position);
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct AsarFileMetadata {
    offset: u64,
    size: u64,
    integrity: Option<serde_json::Value>,
}

#[derive(Debug)]
struct AsarIntegrityTarget {
    data_offset: u64,
    file_offset: u64,
    file_size: u64,
    block_size: u64,
    hash_span: Range<usize>,
    block_spans: Vec<Range<usize>>,
    has_blocks: bool,
}

fn skip_json_whitespace(bytes: &[u8], mut cursor: usize) -> usize {
    while bytes
        .get(cursor)
        .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
    {
        cursor += 1;
    }
    cursor
}

fn parse_json_string_at(bytes: &[u8], start: usize) -> Option<(String, usize, Range<usize>)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut cursor = start + 1;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor = cursor.checked_add(2)?,
            b'"' => {
                let end = cursor + 1;
                let value = serde_json::from_slice::<String>(&bytes[start..end]).ok()?;
                return Some((value, end, start + 1..cursor));
            }
            _ => cursor += 1,
        }
    }
    None
}

fn json_value_end(bytes: &[u8], start: usize) -> Option<usize> {
    match *bytes.get(start)? {
        b'"' => parse_json_string_at(bytes, start).map(|(_, end, _)| end),
        b'{' | b'[' => {
            let mut closing = Vec::new();
            closing.push(if bytes[start] == b'{' { b'}' } else { b']' });
            let mut cursor = start + 1;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'"' => {
                        let (_, end, _) = parse_json_string_at(bytes, cursor)?;
                        cursor = end;
                    }
                    b'{' => {
                        closing.push(b'}');
                        cursor += 1;
                    }
                    b'[' => {
                        closing.push(b']');
                        cursor += 1;
                    }
                    b'}' | b']' => {
                        if closing.pop()? != bytes[cursor] {
                            return None;
                        }
                        cursor += 1;
                        if closing.is_empty() {
                            return Some(cursor);
                        }
                    }
                    _ => cursor += 1,
                }
            }
            None
        }
        _ => {
            let mut cursor = start;
            while cursor < bytes.len()
                && !matches!(
                    bytes[cursor],
                    b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t'
                )
            {
                cursor += 1;
            }
            (cursor > start).then_some(cursor)
        }
    }
}

fn find_json_object_member_value(
    bytes: &[u8],
    object: Range<usize>,
    wanted_key: &str,
) -> Option<Range<usize>> {
    if bytes.get(object.start) != Some(&b'{') || object.end > bytes.len() {
        return None;
    }
    let mut cursor = object.start + 1;
    loop {
        cursor = skip_json_whitespace(bytes, cursor);
        if bytes.get(cursor) == Some(&b'}') || cursor >= object.end {
            return None;
        }
        let (key, key_end, _) = parse_json_string_at(bytes, cursor)?;
        cursor = skip_json_whitespace(bytes, key_end);
        if bytes.get(cursor) != Some(&b':') {
            return None;
        }
        let value_start = skip_json_whitespace(bytes, cursor + 1);
        let value_end = json_value_end(bytes, value_start)?;
        if key == wanted_key {
            return Some(value_start..value_end);
        }
        cursor = skip_json_whitespace(bytes, value_end);
        if bytes.get(cursor) == Some(&b',') {
            cursor += 1;
        } else if bytes.get(cursor) != Some(&b'}') {
            return None;
        }
    }
}

fn matching_json_object_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut cursor = start;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'"' => {
                let (_, end, _) = parse_json_string_at(bytes, cursor)?;
                cursor = end;
            }
            b'{' => {
                depth += 1;
                cursor += 1;
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                cursor += 1;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            _ => cursor += 1,
        }
    }
    None
}

fn find_asar_file_metadata(
    value: &serde_json::Value,
    changed_offset: u64,
    changed_len: u64,
) -> Option<AsarFileMetadata> {
    if let Some(object) = value.as_object() {
        let offset = object
            .get("offset")
            .and_then(serde_json::Value::as_str)
            .and_then(|offset| offset.parse::<u64>().ok())
            .or_else(|| object.get("offset").and_then(serde_json::Value::as_u64));
        let size = object.get("size").and_then(serde_json::Value::as_u64);
        if let (Some(offset), Some(size)) = (offset, size) {
            let end = offset.checked_add(size)?;
            let changed_end = changed_offset.checked_add(changed_len)?;
            if changed_offset >= offset && changed_end <= end {
                return Some(AsarFileMetadata {
                    offset,
                    size,
                    integrity: object.get("integrity").cloned(),
                });
            }
        }
        for child in object.values() {
            if let Some(found) = find_asar_file_metadata(child, changed_offset, changed_len) {
                return Some(found);
            }
        }
    } else if let Some(array) = value.as_array() {
        for child in array {
            if let Some(found) = find_asar_file_metadata(child, changed_offset, changed_len) {
                return Some(found);
            }
        }
    }
    None
}

fn find_asar_file_object_span(
    header_json: &[u8],
    expected_offset: u64,
    expected_size: u64,
) -> Option<Range<usize>> {
    let mut object_stack = Vec::new();
    let mut cursor = 0usize;
    while cursor < header_json.len() {
        match header_json[cursor] {
            b'{' => {
                object_stack.push(cursor);
                cursor += 1;
            }
            b'}' => {
                object_stack.pop()?;
                cursor += 1;
            }
            b'"' => {
                let (key, key_end, _) = parse_json_string_at(header_json, cursor)?;
                let after_key = skip_json_whitespace(header_json, key_end);
                if key == "offset" && header_json.get(after_key) == Some(&b':') {
                    let value_start = skip_json_whitespace(header_json, after_key + 1);
                    if let Some((value, value_end, _)) =
                        parse_json_string_at(header_json, value_start)
                    {
                        if value.parse::<u64>().ok() == Some(expected_offset) {
                            if let Some(object_start) = object_stack.last().copied() {
                                if let Some(object_end) =
                                    matching_json_object_end(header_json, object_start)
                                {
                                    let span = object_start..object_end;
                                    let object = serde_json::from_slice::<serde_json::Value>(
                                        &header_json[span.clone()],
                                    )
                                    .ok();
                                    let size_matches = object
                                        .as_ref()
                                        .and_then(|object| object.get("size"))
                                        .and_then(serde_json::Value::as_u64)
                                        == Some(expected_size);
                                    if size_matches {
                                        return Some(span);
                                    }
                                }
                            }
                        }
                        cursor = value_end;
                    } else {
                        cursor = key_end;
                    }
                } else {
                    cursor = key_end;
                }
            }
            _ => cursor += 1,
        }
    }
    None
}

fn json_array_string_spans(bytes: &[u8], array: Range<usize>) -> Option<Vec<Range<usize>>> {
    if bytes.get(array.start) != Some(&b'[') || array.end > bytes.len() {
        return None;
    }
    let mut spans = Vec::new();
    let mut cursor = array.start + 1;
    loop {
        cursor = skip_json_whitespace(bytes, cursor);
        match bytes.get(cursor) {
            Some(b']') => return Some(spans),
            Some(b'"') => {
                let (_, end, contents) = parse_json_string_at(bytes, cursor)?;
                spans.push(contents);
                cursor = skip_json_whitespace(bytes, end);
                match bytes.get(cursor) {
                    Some(b',') => cursor += 1,
                    Some(b']') => return Some(spans),
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash_asar_file_region(
    path: &Path,
    absolute_offset: u64,
    size: u64,
    block_size: u64,
) -> Result<(String, Vec<String>), EngineError> {
    if block_size == 0 {
        return Err(EngineError::Msix(
            "Codex app.asar integrity block size is zero".to_string(),
        ));
    }
    let mut file = fs::File::open(path)
        .map_err(|error| io_err("open Codex app.asar member for integrity refresh", error))?;
    file.seek(SeekFrom::Start(absolute_offset))
        .map_err(|error| io_err("seek Codex app.asar member for integrity refresh", error))?;
    let mut full_hash = Sha256::new();
    let mut blocks = Vec::new();
    let mut remaining = size;
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        let mut block_hash = Sha256::new();
        let mut block_remaining = remaining.min(block_size);
        while block_remaining > 0 {
            let read_len = block_remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..read_len]).map_err(|error| {
                io_err("read Codex app.asar member for integrity refresh", error)
            })?;
            full_hash.update(&buffer[..read_len]);
            block_hash.update(&buffer[..read_len]);
            block_remaining -= read_len as u64;
        }
        blocks.push(
            block_hash
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        );
        remaining -= remaining.min(block_size);
    }
    let full_hash = full_hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((full_hash, blocks))
}

fn asar_integrity_target(
    app_asar: &Path,
    changed_offset: u64,
    changed_len: usize,
) -> Result<Option<AsarIntegrityTarget>, EngineError> {
    let mut file = fs::File::open(app_asar)
        .map_err(|error| io_err("open Codex app.asar integrity header", error))?;
    let file_len = file
        .metadata()
        .map_err(|error| io_err("read Codex app.asar integrity metadata", error))?
        .len();
    if file_len < 16 {
        return Ok(None);
    }
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)
        .map_err(|error| io_err("read Codex app.asar header prefix", error))?;
    let read_u32 = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if read_u32(&prefix[0..4]) != 4 {
        // Small synthetic fixtures and older non-ASAR test payloads are not
        // Electron archives, so the integrity refresh is intentionally a no-op.
        return Ok(None);
    }
    let header_size = u64::from(read_u32(&prefix[4..8]));
    let json_len = u64::from(read_u32(&prefix[12..16]));
    let data_offset = 8u64
        .checked_add(header_size)
        .ok_or_else(|| EngineError::Msix("Codex app.asar header length overflow".to_string()))?;
    let json_end = 16u64
        .checked_add(json_len)
        .ok_or_else(|| EngineError::Msix("Codex app.asar JSON length overflow".to_string()))?;
    if header_size < 8 || json_end > data_offset || data_offset > file_len {
        return Err(EngineError::Msix(
            "Codex app.asar has an invalid header while refreshing integrity".to_string(),
        ));
    }
    let json_len = usize::try_from(json_len)
        .map_err(|_| EngineError::Msix("Codex app.asar header is too large".to_string()))?;
    let mut header_json = vec![0u8; json_len];
    file.seek(SeekFrom::Start(16))
        .and_then(|_| file.read_exact(&mut header_json))
        .map_err(|error| io_err("read Codex app.asar JSON header", error))?;
    let root = serde_json::from_slice::<serde_json::Value>(&header_json).map_err(|error| {
        EngineError::Msix(format!("parse Codex app.asar integrity header: {error}"))
    })?;
    let Some(relative_offset) = changed_offset.checked_sub(data_offset) else {
        return Ok(None);
    };
    let Some(metadata) = find_asar_file_metadata(&root, relative_offset, changed_len as u64) else {
        return Ok(None);
    };
    let Some(integrity) = metadata.integrity.as_ref() else {
        return Ok(None);
    };
    let algorithm = integrity
        .get("algorithm")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if !algorithm.eq_ignore_ascii_case("SHA256") {
        return Err(EngineError::Msix(format!(
            "unsupported Codex app.asar integrity algorithm: {algorithm}"
        )));
    }
    let block_size = integrity
        .get("blockSize")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(metadata.size.max(1));
    if block_size == 0 {
        return Err(EngineError::Msix(
            "Codex app.asar integrity block size is zero".to_string(),
        ));
    }
    let Some(object_span) =
        find_asar_file_object_span(&header_json, metadata.offset, metadata.size)
    else {
        return Err(EngineError::Msix(
            "could not locate the patched Codex app.asar member metadata".to_string(),
        ));
    };
    let integrity_span = find_json_object_member_value(&header_json, object_span, "integrity")
        .ok_or_else(|| {
            EngineError::Msix(
                "could not locate Codex app.asar member integrity metadata".to_string(),
            )
        })?;
    let integrity_object =
        serde_json::from_slice::<serde_json::Value>(&header_json[integrity_span.clone()]).map_err(
            |error| EngineError::Msix(format!("parse Codex app.asar member integrity: {error}")),
        )?;
    let hash_value = find_json_object_member_value(&header_json, integrity_span.clone(), "hash")
        .ok_or_else(|| EngineError::Msix("Codex app.asar member hash is missing".to_string()))?;
    let (_, _, hash_span) = parse_json_string_at(&header_json, hash_value.start)
        .filter(|(_, end, _)| *end == hash_value.end)
        .ok_or_else(|| EngineError::Msix("Codex app.asar member hash is invalid".to_string()))?;
    let has_blocks = integrity_object.get("blocks").is_some();
    let block_spans = if has_blocks {
        let blocks_value = find_json_object_member_value(&header_json, integrity_span, "blocks")
            .ok_or_else(|| {
                EngineError::Msix("Codex app.asar member block hashes are invalid".to_string())
            })?;
        json_array_string_spans(&header_json, blocks_value).ok_or_else(|| {
            EngineError::Msix("Codex app.asar member block hashes are invalid".to_string())
        })?
    } else {
        Vec::new()
    };
    if hash_span.len() != 64 || block_spans.iter().any(|span| span.len() != 64) {
        return Err(EngineError::Msix(
            "Codex app.asar SHA256 metadata has an unexpected width".to_string(),
        ));
    }
    let expected_blocks = if metadata.size == 0 {
        0
    } else {
        metadata.size.div_ceil(block_size) as usize
    };
    if has_blocks && block_spans.len() != expected_blocks {
        return Err(EngineError::Msix(format!(
            "Codex app.asar member block metadata has an unexpected count: expected={expected_blocks} actual={}",
            block_spans.len()
        )));
    }
    Ok(Some(AsarIntegrityTarget {
        data_offset,
        file_offset: metadata.offset,
        file_size: metadata.size,
        block_size,
        hash_span,
        block_spans,
        has_blocks,
    }))
}

fn refresh_asar_file_integrity(
    app_asar: &Path,
    changed_offset: u64,
    changed_len: usize,
) -> Result<(), EngineError> {
    let Some(target) = asar_integrity_target(app_asar, changed_offset, changed_len)? else {
        return Ok(());
    };
    refresh_asar_integrity_target(app_asar, &target)
}

fn refresh_asar_integrity_target(
    app_asar: &Path,
    target: &AsarIntegrityTarget,
) -> Result<(), EngineError> {
    let absolute_data_offset = target
        .data_offset
        .checked_add(target.file_offset)
        .ok_or_else(|| EngineError::Msix("Codex app.asar member offset overflow".to_string()))?;
    let (hash, blocks) = hash_asar_file_region(
        app_asar,
        absolute_data_offset,
        target.file_size,
        target.block_size,
    )?;
    if target.has_blocks && target.block_spans.len() != blocks.len() {
        return Err(EngineError::Msix(
            "Codex app.asar member block hash count changed".to_string(),
        ));
    }
    let mut existing = fs::File::open(app_asar)
        .map_err(|error| io_err("open Codex app.asar to verify integrity", error))?;
    let mut current_hash = vec![0u8; target.hash_span.len()];
    existing
        .seek(SeekFrom::Start(16 + target.hash_span.start as u64))
        .and_then(|_| existing.read_exact(&mut current_hash))
        .map_err(|error| io_err("read Codex app.asar file hash", error))?;
    let mut integrity_matches = current_hash.eq_ignore_ascii_case(hash.as_bytes());
    for (span, block_hash) in target.block_spans.iter().zip(blocks.iter()) {
        let mut current_block = vec![0u8; span.len()];
        existing
            .seek(SeekFrom::Start(16 + span.start as u64))
            .and_then(|_| existing.read_exact(&mut current_block))
            .map_err(|error| io_err("read Codex app.asar block hash", error))?;
        integrity_matches &= current_block.eq_ignore_ascii_case(block_hash.as_bytes());
    }
    if integrity_matches {
        return Ok(());
    }
    drop(existing);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(app_asar)
        .map_err(|error| io_err("open Codex app.asar to refresh integrity", error))?;
    file.seek(SeekFrom::Start(16 + target.hash_span.start as u64))
        .and_then(|_| file.write_all(hash.as_bytes()))
        .map_err(|error| io_err("write Codex app.asar file hash", error))?;
    for (span, block_hash) in target.block_spans.iter().zip(blocks.iter()) {
        file.seek(SeekFrom::Start(16 + span.start as u64))
            .and_then(|_| file.write_all(block_hash.as_bytes()))
            .map_err(|error| io_err("write Codex app.asar block hash", error))?;
    }
    file.flush()
        .map_err(|error| io_err("flush Codex app.asar integrity header", error))?;
    log::info!(
        "refreshed Codex app.asar member integrity path={} member_offset={} member_size={} blocks={}",
        app_asar.display(),
        target.file_offset,
        target.file_size,
        blocks.len()
    );
    Ok(())
}

#[derive(Debug)]
enum PeResourceName {
    Named(String),
    Id,
}

#[derive(Debug)]
struct PeSectionRange {
    virtual_address: u32,
    virtual_size: u32,
    raw_offset: u32,
    raw_size: u32,
}

fn read_pe_u16(bytes: &[u8], offset: usize, context: &str) -> Result<u16, EngineError> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| EngineError::Msix(format!("{context} offset overflow")))?;
    let raw = bytes
        .get(offset..end)
        .ok_or_else(|| EngineError::Msix(format!("{context} is outside the executable")))?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}

fn read_pe_u32(bytes: &[u8], offset: usize, context: &str) -> Result<u32, EngineError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| EngineError::Msix(format!("{context} offset overflow")))?;
    let raw = bytes
        .get(offset..end)
        .ok_or_else(|| EngineError::Msix(format!("{context} is outside the executable")))?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn pe_rva_to_file_offset(rva: u32, sections: &[PeSectionRange]) -> Result<usize, EngineError> {
    for section in sections {
        let span = section.virtual_size.max(section.raw_size);
        let end = section
            .virtual_address
            .checked_add(span)
            .ok_or_else(|| EngineError::Msix("Codex PE section range overflow".to_string()))?;
        if rva >= section.virtual_address && rva < end {
            let delta = rva - section.virtual_address;
            if delta >= section.raw_size {
                break;
            }
            let file_offset = section
                .raw_offset
                .checked_add(delta)
                .ok_or_else(|| EngineError::Msix("Codex PE file offset overflow".to_string()))?;
            return usize::try_from(file_offset)
                .map_err(|_| EngineError::Msix("Codex PE file offset overflow".to_string()));
        }
    }
    Err(EngineError::Msix(format!(
        "Codex PE resource RVA {rva:#x} is not backed by file data"
    )))
}

fn pe_resource_directory_entries(
    bytes: &[u8],
    resource_root: usize,
    resource_size: usize,
    directory_offset: usize,
) -> Result<Vec<(PeResourceName, u32)>, EngineError> {
    let directory_end = directory_offset
        .checked_add(16)
        .ok_or_else(|| EngineError::Msix("Codex PE resource directory overflow".to_string()))?;
    if directory_end > resource_size {
        return Err(EngineError::Msix(
            "Codex PE resource directory is outside its declared section".to_string(),
        ));
    }
    let directory = resource_root + directory_offset;
    let named_count = usize::from(read_pe_u16(
        bytes,
        directory + 12,
        "Codex PE named resource count",
    )?);
    let id_count = usize::from(read_pe_u16(
        bytes,
        directory + 14,
        "Codex PE numeric resource count",
    )?);
    let entry_count = named_count
        .checked_add(id_count)
        .ok_or_else(|| EngineError::Msix("Codex PE resource count overflow".to_string()))?;
    let entries_start = directory_end;
    let entries_end = entries_start
        .checked_add(entry_count.checked_mul(8).ok_or_else(|| {
            EngineError::Msix("Codex PE resource entry table overflow".to_string())
        })?)
        .ok_or_else(|| EngineError::Msix("Codex PE resource entry table overflow".to_string()))?;
    if entries_end > resource_size {
        return Err(EngineError::Msix(
            "Codex PE resource entry table is outside its declared section".to_string(),
        ));
    }

    let mut entries = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let entry = resource_root + entries_start + index * 8;
        let raw_name = read_pe_u32(bytes, entry, "Codex PE resource name")?;
        let target = read_pe_u32(bytes, entry + 4, "Codex PE resource target")?;
        let name = if raw_name & 0x8000_0000 != 0 {
            let name_offset = usize::try_from(raw_name & 0x7fff_ffff)
                .map_err(|_| EngineError::Msix("Codex PE resource name overflow".to_string()))?;
            let length = usize::from(read_pe_u16(
                bytes,
                resource_root + name_offset,
                "Codex PE resource name length",
            )?);
            let name_start = resource_root
                .checked_add(name_offset)
                .and_then(|offset| offset.checked_add(2))
                .ok_or_else(|| EngineError::Msix("Codex PE resource name overflow".to_string()))?;
            let name_end = name_start
                .checked_add(length.checked_mul(2).ok_or_else(|| {
                    EngineError::Msix("Codex PE resource name length overflow".to_string())
                })?)
                .ok_or_else(|| {
                    EngineError::Msix("Codex PE resource name length overflow".to_string())
                })?;
            if name_end > resource_root + resource_size {
                return Err(EngineError::Msix(
                    "Codex PE resource name is outside its declared section".to_string(),
                ));
            }
            let utf16 = bytes.get(name_start..name_end).ok_or_else(|| {
                EngineError::Msix("Codex PE resource name is outside the executable".to_string())
            })?;
            let units = utf16
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
            PeResourceName::Named(String::from_utf16_lossy(&units.collect::<Vec<_>>()))
        } else {
            PeResourceName::Id
        };
        entries.push((name, target));
    }
    Ok(entries)
}

fn collect_pe_resource_data_entries(
    bytes: &[u8],
    resource_root: usize,
    resource_size: usize,
    directory_offset: usize,
    depth: usize,
    leaves: &mut Vec<usize>,
) -> Result<(), EngineError> {
    if depth > 4 {
        return Err(EngineError::Msix(
            "Codex PE resource tree is deeper than expected".to_string(),
        ));
    }
    for (_, target) in
        pe_resource_directory_entries(bytes, resource_root, resource_size, directory_offset)?
    {
        let child_offset = usize::try_from(target & 0x7fff_ffff)
            .map_err(|_| EngineError::Msix("Codex PE resource offset overflow".to_string()))?;
        if target & 0x8000_0000 != 0 {
            collect_pe_resource_data_entries(
                bytes,
                resource_root,
                resource_size,
                child_offset,
                depth + 1,
                leaves,
            )?;
        } else {
            leaves.push(child_offset);
        }
    }
    Ok(())
}

fn electron_asar_integrity_value_spans(bytes: &[u8]) -> Result<Vec<Range<usize>>, EngineError> {
    let document = serde_json::from_slice::<serde_json::Value>(bytes).map_err(|error| {
        EngineError::Msix(format!(
            "parse Codex ElectronAsar integrity resource: {error}"
        ))
    })?;
    let Some(records) = document.as_array() else {
        return Err(EngineError::Msix(
            "Codex ElectronAsar integrity resource is not a JSON array".to_string(),
        ));
    };
    let mut cursor = skip_json_whitespace(bytes, 1);
    let mut spans = Vec::new();
    for record in records {
        let object_start = cursor;
        let object_end = matching_json_object_end(bytes, object_start).ok_or_else(|| {
            EngineError::Msix("Codex ElectronAsar integrity resource has invalid JSON".to_string())
        })?;
        let object = object_start..object_end;
        let is_app_asar = record
            .get("file")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| path.eq_ignore_ascii_case("resources\\app.asar"));
        let uses_sha256 = record
            .get("alg")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|algorithm| algorithm.eq_ignore_ascii_case("SHA256"));
        if is_app_asar && uses_sha256 {
            let value = find_json_object_member_value(bytes, object, "value").ok_or_else(|| {
                EngineError::Msix("Codex ElectronAsar integrity value is missing".to_string())
            })?;
            let (_, value_end, value_span) = parse_json_string_at(bytes, value.start)
                .filter(|(_, value_end, _)| *value_end == value.end)
                .ok_or_else(|| {
                    EngineError::Msix("Codex ElectronAsar integrity value is invalid".to_string())
                })?;
            if value_span.len() != 64
                || !bytes[value_span.clone()].iter().all(u8::is_ascii_hexdigit)
                || value_end != value.end
            {
                return Err(EngineError::Msix(
                    "Codex ElectronAsar integrity value is not a 64-character SHA256".to_string(),
                ));
            }
            spans.push(value_span);
        }
        cursor = skip_json_whitespace(bytes, object_end);
        if bytes.get(cursor) == Some(&b',') {
            cursor = skip_json_whitespace(bytes, cursor + 1);
        }
    }
    if spans.is_empty() {
        return Err(EngineError::Msix(
            "Codex PE has no resources\\app.asar ElectronAsar integrity record".to_string(),
        ));
    }
    Ok(spans)
}

fn patch_pe_electron_asar_integrity(
    executable: &mut [u8],
    expected_header_sha256: &str,
) -> Result<Option<bool>, EngineError> {
    if expected_header_sha256.len() != 64
        || !expected_header_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(EngineError::Msix(
            "Codex app.asar header hash is not a SHA256".to_string(),
        ));
    }
    let pe_offset = usize::try_from(read_pe_u32(executable, 0x3c, "Codex PE header offset")?)
        .map_err(|_| EngineError::Msix("Codex PE header offset overflow".to_string()))?;
    if executable.get(pe_offset..pe_offset + 4) != Some(b"PE\0\0") {
        return Err(EngineError::Msix(
            "Codex application executable has an invalid PE signature".to_string(),
        ));
    }
    let section_count = usize::from(read_pe_u16(
        executable,
        pe_offset + 6,
        "Codex PE section count",
    )?);
    let optional_size = usize::from(read_pe_u16(
        executable,
        pe_offset + 20,
        "Codex PE optional-header size",
    )?);
    let optional_start = pe_offset + 24;
    let optional_end = optional_start
        .checked_add(optional_size)
        .ok_or_else(|| EngineError::Msix("Codex PE optional-header overflow".to_string()))?;
    if optional_end > executable.len() {
        return Err(EngineError::Msix(
            "Codex PE optional header is outside the executable".to_string(),
        ));
    }
    let magic = read_pe_u16(executable, optional_start, "Codex PE optional-header magic")?;
    let data_directories = match magic {
        0x10b => optional_start + 96,
        0x20b => optional_start + 112,
        _ => {
            return Err(EngineError::Msix(
                "Codex PE optional-header format is unsupported".to_string(),
            ))
        }
    };
    if data_directories
        .checked_add(3 * 8)
        .is_none_or(|end| end > optional_end)
    {
        return Ok(None);
    }
    let resource_rva = read_pe_u32(
        executable,
        data_directories + 2 * 8,
        "Codex PE resource RVA",
    )?;
    let resource_size = usize::try_from(read_pe_u32(
        executable,
        data_directories + 2 * 8 + 4,
        "Codex PE resource size",
    )?)
    .map_err(|_| EngineError::Msix("Codex PE resource size overflow".to_string()))?;
    if resource_rva == 0 || resource_size < 16 {
        return Ok(None);
    }

    let section_table = optional_end;
    let mut sections = Vec::with_capacity(section_count);
    for index in 0..section_count {
        let section =
            section_table
                .checked_add(index.checked_mul(40).ok_or_else(|| {
                    EngineError::Msix("Codex PE section table overflow".to_string())
                })?)
                .ok_or_else(|| EngineError::Msix("Codex PE section table overflow".to_string()))?;
        sections.push(PeSectionRange {
            virtual_size: read_pe_u32(executable, section + 8, "Codex PE virtual section size")?,
            virtual_address: read_pe_u32(executable, section + 12, "Codex PE section RVA")?,
            raw_size: read_pe_u32(executable, section + 16, "Codex PE raw section size")?,
            raw_offset: read_pe_u32(executable, section + 20, "Codex PE section file offset")?,
        });
    }
    let resource_root = pe_rva_to_file_offset(resource_rva, &sections)?;
    let resource_end = resource_root
        .checked_add(resource_size)
        .ok_or_else(|| EngineError::Msix("Codex PE resource range overflow".to_string()))?;
    if resource_end > executable.len() {
        return Err(EngineError::Msix(
            "Codex PE resource directory is outside the executable".to_string(),
        ));
    }

    let type_entry = pe_resource_directory_entries(executable, resource_root, resource_size, 0)?
        .into_iter()
        .find(|(name, _)| matches!(name, PeResourceName::Named(value) if value.eq_ignore_ascii_case("INTEGRITY")));
    let Some(type_entry) = type_entry else {
        return Ok(None);
    };
    if type_entry.1 & 0x8000_0000 == 0 {
        return Err(EngineError::Msix(
            "Codex PE INTEGRITY resource is not a directory".to_string(),
        ));
    }
    let integrity_offset = usize::try_from(type_entry.1 & 0x7fff_ffff).map_err(|_| {
        EngineError::Msix("Codex PE integrity resource offset overflow".to_string())
    })?;
    let name_entry = pe_resource_directory_entries(
        executable,
        resource_root,
        resource_size,
        integrity_offset,
    )?
    .into_iter()
    .find(|(name, _)| matches!(name, PeResourceName::Named(value) if value.eq_ignore_ascii_case("ELECTRONASAR")));
    let Some(name_entry) = name_entry else {
        return Ok(None);
    };
    if name_entry.1 & 0x8000_0000 == 0 {
        return Err(EngineError::Msix(
            "Codex PE ELECTRONASAR resource is not a directory".to_string(),
        ));
    }
    let electron_asar_offset = usize::try_from(name_entry.1 & 0x7fff_ffff).map_err(|_| {
        EngineError::Msix("Codex PE ElectronAsar resource offset overflow".to_string())
    })?;
    let mut data_entry_offsets = Vec::new();
    collect_pe_resource_data_entries(
        executable,
        resource_root,
        resource_size,
        electron_asar_offset,
        0,
        &mut data_entry_offsets,
    )?;
    let mut value_spans = Vec::new();
    for data_entry_offset in data_entry_offsets {
        if data_entry_offset + 16 > resource_size {
            return Err(EngineError::Msix(
                "Codex PE ElectronAsar data entry is outside its resource section".to_string(),
            ));
        }
        let data_entry = resource_root + data_entry_offset;
        let data_rva = read_pe_u32(executable, data_entry, "Codex PE resource data RVA")?;
        let data_size = usize::try_from(read_pe_u32(
            executable,
            data_entry + 4,
            "Codex PE resource data size",
        )?)
        .map_err(|_| EngineError::Msix("Codex PE resource data size overflow".to_string()))?;
        let data_start = pe_rva_to_file_offset(data_rva, &sections)?;
        let data_end = data_start.checked_add(data_size).ok_or_else(|| {
            EngineError::Msix("Codex PE resource data range overflow".to_string())
        })?;
        let data = executable.get(data_start..data_end).ok_or_else(|| {
            EngineError::Msix("Codex PE resource data is outside the executable".to_string())
        })?;
        value_spans.extend(
            electron_asar_integrity_value_spans(data)?
                .into_iter()
                .map(|span| (data_start + span.start)..(data_start + span.end)),
        );
    }
    if value_spans.is_empty() {
        return Err(EngineError::Msix(
            "Codex PE has no usable ElectronAsar integrity record".to_string(),
        ));
    }
    let mut changed = false;
    for span in value_spans {
        if span.len() != expected_header_sha256.len() {
            return Err(EngineError::Msix(
                "Codex PE ElectronAsar hash width changed unexpectedly".to_string(),
            ));
        }
        if !executable[span.clone()].eq_ignore_ascii_case(expected_header_sha256.as_bytes()) {
            executable[span].copy_from_slice(expected_header_sha256.as_bytes());
            changed = true;
        }
    }
    Ok(Some(changed))
}

fn app_asar_header_sha256(app_asar: &Path) -> Result<String, EngineError> {
    let mut file =
        fs::File::open(app_asar).map_err(|error| io_err("open Codex app.asar header", error))?;
    let file_len = file
        .metadata()
        .map_err(|error| io_err("inspect Codex app.asar header", error))?
        .len();
    if file_len < 16 {
        return Err(EngineError::Msix(
            "Codex app.asar has an invalid Electron header".to_string(),
        ));
    }
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)
        .map_err(|error| io_err("read Codex app.asar header prefix", error))?;
    if u32::from_le_bytes(prefix[..4].try_into().unwrap()) != 4 {
        return Err(EngineError::Msix(
            "Codex app.asar has an invalid Electron header".to_string(),
        ));
    }
    let header_size = u64::from(u32::from_le_bytes(prefix[4..8].try_into().unwrap()));
    let json_size = usize::try_from(u32::from_le_bytes(prefix[12..16].try_into().unwrap()))
        .map_err(|_| EngineError::Msix("Codex app.asar header is too large".to_string()))?;
    let json_end = 16u64
        .checked_add(json_size as u64)
        .ok_or_else(|| EngineError::Msix("Codex app.asar header length overflow".to_string()))?;
    if header_size < 8 || json_end > file_len || json_end > 8 + header_size {
        return Err(EngineError::Msix(
            "Codex app.asar JSON header is outside its declared bounds".to_string(),
        ));
    }
    let mut header_json = vec![0u8; json_size];
    file.seek(SeekFrom::Start(16))
        .and_then(|_| file.read_exact(&mut header_json))
        .map_err(|error| io_err("read Codex app.asar JSON header", error))?;
    let hash = Sha256::digest(&header_json);
    Ok(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntegrityReplaceStage {
    CommitCore,
    CommitOverlay,
    RestoreCore,
    RestoreOverlay,
}

fn integrity_file_path(install_root: &Path, name: &str) -> PathBuf {
    install_root.join(name)
}

fn validate_sha256_hex(value: &str, label: &str) -> Result<(), EngineError> {
    if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(EngineError::Msix(format!(
            "USB integrity recovery {label} is not a SHA256"
        )))
    }
}

fn require_regular_recovery_file(path: &Path, label: &str) -> Result<(), EngineError> {
    if is_regular_non_reparse_file(path)? {
        Ok(())
    } else {
        Err(EngineError::Msix(format!(
            "USB integrity recovery {label} is missing or is not a regular non-reparse file"
        )))
    }
}

fn write_new_synced_file(path: &Path, bytes: &[u8], label: &str) -> Result<(), EngineError> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| io_err(&format!("create USB integrity recovery {label}"), error))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| io_err(&format!("write USB integrity recovery {label}"), error))
}

fn remove_regular_recovery_file(path: &Path, label: &str) -> Result<(), EngineError> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            require_regular_recovery_file(path, label)?;
            fs::remove_file(path)
                .map_err(|error| io_err(&format!("remove USB integrity recovery {label}"), error))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_err(
            &format!("inspect USB integrity recovery {label}"),
            error,
        )),
    }
}

fn cleanup_usb_integrity_recovery_files(install_root: &Path) -> Result<(), EngineError> {
    // Remove the journal first. A crash after this point leaves only inert,
    // product-owned backups and cannot trigger recovery on the next launch.
    remove_regular_recovery_file(
        &integrity_file_path(install_root, USB_INTEGRITY_RECOVERY_JOURNAL),
        "journal",
    )?;
    remove_regular_recovery_file(
        &integrity_file_path(install_root, USB_INTEGRITY_CORE_BACKUP),
        "core backup",
    )?;
    remove_regular_recovery_file(
        &integrity_file_path(install_root, USB_INTEGRITY_OVERLAY_BACKUP),
        "overlay backup",
    )
}

fn cleanup_orphan_usb_integrity_backups(install_root: &Path) -> Result<(), EngineError> {
    let journal_path = integrity_file_path(install_root, USB_INTEGRITY_RECOVERY_JOURNAL);
    match fs::symlink_metadata(&journal_path) {
        Ok(_) => {
            return Err(EngineError::Msix(
                "USB integrity recovery journal must be processed before another update"
                    .to_string(),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_err("inspect USB integrity recovery journal", error)),
    }
    remove_regular_recovery_file(
        &integrity_file_path(install_root, USB_INTEGRITY_CORE_BACKUP),
        "orphan core backup",
    )?;
    remove_regular_recovery_file(
        &integrity_file_path(install_root, USB_INTEGRITY_OVERLAY_BACKUP),
        "orphan overlay backup",
    )
}

/// Locate one unique top-level overlay value while preserving all source bytes.
/// serde_json accepts duplicate object keys, so recovery rejects duplicates
/// rather than risking a disagreement between the edited and parsed value.
fn unique_overlay_original_sha_span(bytes: &[u8]) -> Result<Range<usize>, EngineError> {
    let _object_end = matching_json_object_end(bytes, 0)
        .ok_or_else(|| EngineError::Msix("USB entry overlay root object is invalid".to_string()))?;
    let mut cursor = 1usize;
    let mut found = None;
    loop {
        cursor = skip_json_whitespace(bytes, cursor);
        if bytes.get(cursor) == Some(&b'}') {
            break;
        }
        let (key, key_end, _) = parse_json_string_at(bytes, cursor)
            .ok_or_else(|| EngineError::Msix("USB entry overlay key is invalid".to_string()))?;
        cursor = skip_json_whitespace(bytes, key_end);
        if bytes.get(cursor) != Some(&b':') {
            return Err(EngineError::Msix(
                "USB entry overlay member is invalid".to_string(),
            ));
        }
        let value_start = skip_json_whitespace(bytes, cursor + 1);
        let value_end = json_value_end(bytes, value_start)
            .ok_or_else(|| EngineError::Msix("USB entry overlay value is invalid".to_string()))?;
        if key == "originalSha256" {
            if found.replace(value_start..value_end).is_some() {
                return Err(EngineError::Msix(
                    "USB entry overlay has duplicate originalSha256 fields".to_string(),
                ));
            }
        }
        cursor = skip_json_whitespace(bytes, value_end);
        match bytes.get(cursor) {
            Some(b',') => cursor += 1,
            Some(b'}') => break,
            _ => {
                return Err(EngineError::Msix(
                    "USB entry overlay object is malformed".to_string(),
                ));
            }
        }
    }
    let value = found.ok_or_else(|| {
        EngineError::Msix("USB entry overlay originalSha256 is missing".to_string())
    })?;
    let (_, end, contents) = parse_json_string_at(bytes, value.start)
        .filter(|(_, end, _)| *end == value.end)
        .ok_or_else(|| {
            EngineError::Msix("USB entry overlay originalSha256 is invalid".to_string())
        })?;
    if end != value.end
        || contents.len() != 64
        || !bytes[contents.clone()].iter().all(u8::is_ascii_hexdigit)
    {
        return Err(EngineError::Msix(
            "USB entry overlay originalSha256 is not a SHA256".to_string(),
        ));
    }
    Ok(contents)
}

fn derive_usb_overlay_with_core_hash(
    old_overlay_bytes: &[u8],
    old_core_sha256: &str,
    new_core_sha256: &str,
) -> Result<Vec<u8>, EngineError> {
    validate_sha256_hex(old_core_sha256, "old core hash")?;
    validate_sha256_hex(new_core_sha256, "new core hash")?;
    let metadata: UsbEntryOverlay = serde_json::from_slice(old_overlay_bytes).map_err(|error| {
        EngineError::Msix(format!(
            "USB direct-entry overlay metadata is invalid: {error}"
        ))
    })?;
    if metadata.schema_version != USB_ENTRY_OVERLAY_SCHEMA
        || metadata.original_executable != USB_ENTRY_ORIGINAL_EXE
        || !metadata
            .original_sha256
            .eq_ignore_ascii_case(old_core_sha256)
    {
        return Err(EngineError::Msix(
            "USB direct-entry overlay does not bind the recovery backup core".to_string(),
        ));
    }
    let span = unique_overlay_original_sha_span(old_overlay_bytes)?;
    let mut new_overlay = Vec::with_capacity(old_overlay_bytes.len());
    new_overlay.extend_from_slice(&old_overlay_bytes[..span.start]);
    new_overlay.extend_from_slice(new_core_sha256.as_bytes());
    new_overlay.extend_from_slice(&old_overlay_bytes[span.end..]);
    let parsed: UsbEntryOverlay = serde_json::from_slice(&new_overlay).map_err(|error| {
        EngineError::Msix(format!("derived USB entry overlay is invalid: {error}"))
    })?;
    if !parsed.original_sha256.eq_ignore_ascii_case(new_core_sha256)
        || parsed.schema_version != metadata.schema_version
        || parsed.entry_executable != metadata.entry_executable
        || parsed.original_executable != metadata.original_executable
        || parsed.shim_sha256 != metadata.shim_sha256
        || parsed.aliases.len() != metadata.aliases.len()
    {
        return Err(EngineError::Msix(
            "derived USB entry overlay changed fields outside the core hash".to_string(),
        ));
    }
    for (derived, original) in parsed.aliases.iter().zip(metadata.aliases.iter()) {
        if derived.executable != original.executable
            || derived.original_executable != original.original_executable
            || derived.original_sha256 != original.original_sha256
            || derived.shim_sha256 != original.shim_sha256
        {
            return Err(EngineError::Msix(
                "derived USB entry overlay changed an alias record".to_string(),
            ));
        }
    }
    Ok(new_overlay)
}

fn replace_integrity_file<F>(
    path: &Path,
    bytes: &[u8],
    stage: IntegrityReplaceStage,
    before_replace: &mut F,
) -> Result<(), EngineError>
where
    F: FnMut(IntegrityReplaceStage) -> Result<(), EngineError>,
{
    before_replace(stage)?;
    replace_file_atomically(path, bytes)
}

fn recover_usb_integrity_transaction_with<F>(
    install_root: &Path,
    before_replace: &mut F,
) -> Result<(), EngineError>
where
    F: FnMut(IntegrityReplaceStage) -> Result<(), EngineError>,
{
    let journal_path = integrity_file_path(install_root, USB_INTEGRITY_RECOVERY_JOURNAL);
    match fs::symlink_metadata(&journal_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return cleanup_orphan_usb_integrity_backups(install_root);
        }
        Err(error) => return Err(io_err("inspect USB integrity recovery journal", error)),
        Ok(_) => {}
    }
    require_regular_recovery_file(&journal_path, "journal")?;
    let journal_bytes = fs::read(&journal_path)
        .map_err(|error| io_err("read USB integrity recovery journal", error))?;
    let journal: UsbIntegrityRecoveryJournal =
        serde_json::from_slice(&journal_bytes).map_err(|error| {
            EngineError::Msix(format!(
                "USB integrity recovery journal is invalid: {error}"
            ))
        })?;
    if journal.schema_version != USB_INTEGRITY_RECOVERY_SCHEMA {
        return Err(EngineError::Msix(
            "USB integrity recovery journal schema is unsupported".to_string(),
        ));
    }
    for (hash, label) in [
        (&journal.old_core_sha256, "old core hash"),
        (&journal.new_core_sha256, "new core hash"),
        (&journal.old_overlay_sha256, "old overlay hash"),
        (&journal.new_overlay_sha256, "new overlay hash"),
        (&journal.asar_header_sha256, "ASAR header hash"),
    ] {
        validate_sha256_hex(hash, label)?;
    }

    let core_path = install_root.join(USB_ENTRY_ORIGINAL_EXE);
    let overlay_path = install_root.join(USB_ENTRY_OVERLAY_FILE);
    let core_backup_path = integrity_file_path(install_root, USB_INTEGRITY_CORE_BACKUP);
    let overlay_backup_path = integrity_file_path(install_root, USB_INTEGRITY_OVERLAY_BACKUP);
    require_regular_recovery_file(&core_path, "CodexCore.dat")?;
    require_regular_recovery_file(&overlay_path, "overlay")?;
    require_regular_recovery_file(&core_backup_path, "core backup")?;
    require_regular_recovery_file(&overlay_backup_path, "overlay backup")?;

    let old_core = fs::read(&core_backup_path)
        .map_err(|error| io_err("read USB integrity core backup", error))?;
    let old_overlay = fs::read(&overlay_backup_path)
        .map_err(|error| io_err("read USB integrity overlay backup", error))?;
    if !sha256_hex(&old_core).eq_ignore_ascii_case(&journal.old_core_sha256)
        || !sha256_hex(&old_overlay).eq_ignore_ascii_case(&journal.old_overlay_sha256)
    {
        return Err(EngineError::Msix(
            "USB integrity recovery backup hash does not match its journal".to_string(),
        ));
    }
    let old_metadata: UsbEntryOverlay = serde_json::from_slice(&old_overlay)
        .map_err(|error| EngineError::Msix(format!("USB overlay backup is invalid: {error}")))?;
    if old_metadata.schema_version != USB_ENTRY_OVERLAY_SCHEMA
        || old_metadata.original_executable != USB_ENTRY_ORIGINAL_EXE
        || !old_metadata
            .original_sha256
            .eq_ignore_ascii_case(&journal.old_core_sha256)
    {
        return Err(EngineError::Msix(
            "USB overlay backup does not bind the old core".to_string(),
        ));
    }
    let mut new_core = old_core.clone();
    if patch_pe_electron_asar_integrity(&mut new_core, &journal.asar_header_sha256)?.is_none() {
        return Err(EngineError::Msix(
            "USB recovery backup has no supported app.asar PE integrity record".to_string(),
        ));
    }
    let derived_new_core_sha256 = sha256_hex(&new_core);
    if !derived_new_core_sha256.eq_ignore_ascii_case(&journal.new_core_sha256) {
        return Err(EngineError::Msix(
            "USB integrity journal new core cannot be derived from its backup".to_string(),
        ));
    }
    let new_overlay = derive_usb_overlay_with_core_hash(
        &old_overlay,
        &journal.old_core_sha256,
        &derived_new_core_sha256,
    )?;
    if !sha256_hex(&new_overlay).eq_ignore_ascii_case(&journal.new_overlay_sha256) {
        return Err(EngineError::Msix(
            "USB integrity journal new overlay cannot be derived from its backup".to_string(),
        ));
    }

    let current_core_sha256 = crate::download::sha256_file(&core_path)?;
    let current_overlay_sha256 = crate::download::sha256_file(&overlay_path)?;
    let core_is_old = current_core_sha256.eq_ignore_ascii_case(&journal.old_core_sha256);
    let core_is_new = current_core_sha256.eq_ignore_ascii_case(&journal.new_core_sha256);
    let overlay_is_old = current_overlay_sha256.eq_ignore_ascii_case(&journal.old_overlay_sha256);
    let overlay_is_new = current_overlay_sha256.eq_ignore_ascii_case(&journal.new_overlay_sha256);

    match (core_is_old, core_is_new, overlay_is_old, overlay_is_new) {
        (true, false, true, false) | (false, true, false, true) => {
            cleanup_usb_integrity_recovery_files(install_root)
        }
        (false, true, true, false) => {
            replace_integrity_file(
                &core_path,
                &old_core,
                IntegrityReplaceStage::RestoreCore,
                before_replace,
            )?;
            if !crate::download::sha256_file(&core_path)?
                .eq_ignore_ascii_case(&journal.old_core_sha256)
            {
                return Err(EngineError::Msix(
                    "USB core rollback did not restore the verified backup".to_string(),
                ));
            }
            cleanup_usb_integrity_recovery_files(install_root)
        }
        (true, false, false, true) => {
            replace_integrity_file(
                &overlay_path,
                &old_overlay,
                IntegrityReplaceStage::RestoreOverlay,
                before_replace,
            )?;
            if !crate::download::sha256_file(&overlay_path)?
                .eq_ignore_ascii_case(&journal.old_overlay_sha256)
            {
                return Err(EngineError::Msix(
                    "USB overlay rollback did not restore the verified backup".to_string(),
                ));
            }
            cleanup_usb_integrity_recovery_files(install_root)
        }
        _ => Err(EngineError::Msix(
            "USB Codex core and overlay do not match a recognized recovery state; launch refused"
                .to_string(),
        )),
    }
}

/// Resolve a prepared USB PE/overlay transaction before executable selection.
/// The caller must have validated USB mode; requiring a direct-entry overlay
/// is a separate policy decision used by newer bundle schemas.
/// This function is called while the manager's Launch operation lock is held;
/// it never turns an unjournaled hash mismatch into a success.
pub(crate) fn recover_usb_codex_integrity_before_launch(
    install_root: &Path,
    usb_integrity_transaction: bool,
) -> Result<(), EngineError> {
    if !usb_integrity_transaction {
        return Ok(());
    }
    let journal = integrity_file_path(install_root, USB_INTEGRITY_RECOVERY_JOURNAL);
    let overlay = install_root.join(USB_ENTRY_OVERLAY_FILE);
    let journal_exists = match fs::symlink_metadata(&journal) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(io_err("inspect USB integrity recovery journal", error)),
    };
    let overlay_exists = match fs::symlink_metadata(&overlay) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(io_err("inspect USB entry overlay", error)),
    };
    if !journal_exists && !overlay_exists {
        return Ok(());
    }
    recover_usb_integrity_transaction_with(install_root, &mut |_| Ok(()))
}

fn commit_usb_integrity_transaction_with<F>(
    install_root: &Path,
    old_core: &[u8],
    new_core: &[u8],
    old_overlay: &[u8],
    new_overlay: &[u8],
    asar_header_sha256: &str,
    before_replace: &mut F,
) -> Result<(), EngineError>
where
    F: FnMut(IntegrityReplaceStage) -> Result<(), EngineError>,
{
    cleanup_orphan_usb_integrity_backups(install_root)?;
    validate_sha256_hex(asar_header_sha256, "ASAR header hash")?;
    let core_path = install_root.join(USB_ENTRY_ORIGINAL_EXE);
    let overlay_path = install_root.join(USB_ENTRY_OVERLAY_FILE);
    require_regular_recovery_file(&core_path, "CodexCore.dat")?;
    require_regular_recovery_file(&overlay_path, "overlay")?;
    let journal_path = integrity_file_path(install_root, USB_INTEGRITY_RECOVERY_JOURNAL);
    let core_backup_path = integrity_file_path(install_root, USB_INTEGRITY_CORE_BACKUP);
    let overlay_backup_path = integrity_file_path(install_root, USB_INTEGRITY_OVERLAY_BACKUP);
    let old_core_sha256 = sha256_hex(old_core);
    let new_core_sha256 = sha256_hex(new_core);
    let old_overlay_sha256 = sha256_hex(old_overlay);
    let new_overlay_sha256 = sha256_hex(new_overlay);
    if !crate::download::sha256_file(&core_path)?.eq_ignore_ascii_case(&old_core_sha256)
        || !crate::download::sha256_file(&overlay_path)?.eq_ignore_ascii_case(&old_overlay_sha256)
    {
        return Err(EngineError::Msix(
            "USB Codex core or overlay changed before integrity transaction".to_string(),
        ));
    }

    let journal = UsbIntegrityRecoveryJournal {
        schema_version: USB_INTEGRITY_RECOVERY_SCHEMA,
        old_core_sha256,
        new_core_sha256,
        old_overlay_sha256,
        new_overlay_sha256,
        asar_header_sha256: asar_header_sha256.to_ascii_lowercase(),
    };
    let journal_bytes = serde_json::to_vec_pretty(&journal)
        .map_err(|error| EngineError::Msix(format!("encode USB integrity journal: {error}")))?;

    if let Err(error) = write_new_synced_file(&core_backup_path, old_core, "core backup") {
        let _ = remove_regular_recovery_file(&core_backup_path, "partial core backup");
        return Err(error);
    }
    if let Err(error) = write_new_synced_file(&overlay_backup_path, old_overlay, "overlay backup") {
        let _ = remove_regular_recovery_file(&core_backup_path, "core backup");
        let _ = remove_regular_recovery_file(&overlay_backup_path, "partial overlay backup");
        return Err(error);
    }
    for (path, expected, label) in [
        (&core_backup_path, &journal.old_core_sha256, "core backup"),
        (
            &overlay_backup_path,
            &journal.old_overlay_sha256,
            "overlay backup",
        ),
    ] {
        if !crate::download::sha256_file(path)?.eq_ignore_ascii_case(expected) {
            let _ = remove_regular_recovery_file(&core_backup_path, "core backup");
            let _ = remove_regular_recovery_file(&overlay_backup_path, "overlay backup");
            return Err(EngineError::Msix(format!(
                "USB integrity {label} failed its write verification"
            )));
        }
    }
    if let Err(error) = replace_file_atomically(&journal_path, &journal_bytes) {
        let _ = remove_regular_recovery_file(&core_backup_path, "core backup");
        let _ = remove_regular_recovery_file(&overlay_backup_path, "overlay backup");
        return Err(error);
    }
    require_regular_recovery_file(&journal_path, "journal")?;
    if !crate::download::sha256_file(&journal_path)?
        .eq_ignore_ascii_case(&sha256_hex(&journal_bytes))
    {
        return Err(EngineError::Msix(
            "USB integrity recovery journal failed its write verification".to_string(),
        ));
    }

    let commit_result = (|| {
        replace_integrity_file(
            &core_path,
            new_core,
            IntegrityReplaceStage::CommitCore,
            before_replace,
        )?;
        replace_integrity_file(
            &overlay_path,
            new_overlay,
            IntegrityReplaceStage::CommitOverlay,
            before_replace,
        )?;
        if !crate::download::sha256_file(&core_path)?.eq_ignore_ascii_case(&journal.new_core_sha256)
            || !crate::download::sha256_file(&overlay_path)?
                .eq_ignore_ascii_case(&journal.new_overlay_sha256)
        {
            return Err(EngineError::Msix(
                "USB integrity transaction did not commit both files".to_string(),
            ));
        }
        cleanup_usb_integrity_recovery_files(install_root)
    })();
    match commit_result {
        Ok(()) => Ok(()),
        Err(commit_error) => {
            match recover_usb_integrity_transaction_with(install_root, before_replace) {
                Ok(()) => Err(commit_error),
                Err(recovery_error) => Err(EngineError::Msix(format!(
                    "{commit_error}; USB integrity recovery remains pending: {recovery_error}"
                ))),
            }
        }
    }
}

fn refresh_embedded_asar_integrity(
    install_root: &Path,
    usb_integrity_transaction: bool,
) -> Result<bool, EngineError> {
    let app_asar = install_root.join("resources").join("app.asar");
    if !app_asar.is_file() {
        return Ok(false);
    }
    let overlay_path = install_root.join(USB_ENTRY_OVERLAY_FILE);
    let is_usb_overlay = match fs::symlink_metadata(&overlay_path) {
        Ok(_) if usb_integrity_transaction => {
            require_regular_recovery_file(&overlay_path, "overlay")?;
            true
        }
        // An overlay filename is not proof that this process is authorized to
        // update USB core/overlay state. Leave the entire USB integrity set
        // untouched in ordinary portable mode.
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(io_err("inspect USB direct-entry overlay metadata", error)),
    };
    let executable = if is_usb_overlay {
        install_root.join(USB_ENTRY_ORIGINAL_EXE)
    } else if let Some(executable) = installed_app_exe(install_root) {
        executable
    } else {
        return Ok(false);
    };
    if !is_regular_non_reparse_file(&executable)? {
        return Err(EngineError::Msix(format!(
            "Codex launch executable is not a regular file: {}",
            executable.display()
        )));
    }
    let header_hash = app_asar_header_sha256(&app_asar)?;
    let mut executable_bytes = fs::read(&executable)
        .map_err(|error| io_err("read Codex executable for ASAR integrity", error))?;
    let original_executable_bytes = executable_bytes.clone();
    let old_core_sha256 = sha256_hex(&original_executable_bytes);
    let old_overlay_bytes = if is_usb_overlay {
        let bytes = fs::read(&overlay_path)
            .map_err(|error| io_err("read USB direct-entry overlay metadata", error))?;
        let metadata: UsbEntryOverlay = serde_json::from_slice(&bytes).map_err(|error| {
            EngineError::Msix(format!(
                "USB direct-entry overlay metadata is invalid: {error}"
            ))
        })?;
        if metadata.schema_version != USB_ENTRY_OVERLAY_SCHEMA
            || metadata.original_executable != USB_ENTRY_ORIGINAL_EXE
            || !metadata
                .original_sha256
                .eq_ignore_ascii_case(&old_core_sha256)
        {
            return Err(EngineError::Msix(
                "USB direct-entry overlay does not match CodexCore.dat before integrity refresh"
                    .to_string(),
            ));
        }
        // Also reject duplicate binding keys before either file is changed.
        let _ = unique_overlay_original_sha_span(&bytes)?;
        Some(bytes)
    } else {
        None
    };
    let Some(executable_patched) =
        patch_pe_electron_asar_integrity(&mut executable_bytes, &header_hash)?
    else {
        return Ok(false);
    };
    if !executable_patched {
        return Ok(false);
    }
    let new_core_sha256 = sha256_hex(&executable_bytes);
    if let Some(old_overlay) = old_overlay_bytes {
        let new_overlay =
            derive_usb_overlay_with_core_hash(&old_overlay, &old_core_sha256, &new_core_sha256)?;
        let mut no_fault = |_| Ok(());
        commit_usb_integrity_transaction_with(
            install_root,
            &original_executable_bytes,
            &executable_bytes,
            &old_overlay,
            &new_overlay,
            &header_hash,
            &mut no_fault,
        )?;
    } else {
        replace_file_atomically(&executable, &executable_bytes)?;
    }
    log::info!(
        "refreshed Codex ElectronAsar PE resource path={} header_sha256={} usb_transaction={is_usb_overlay}",
        executable.display(),
        header_hash
    );
    Ok(true)
}

fn patch_asar_bytes_in_place(
    app_asar: &Path,
    offset: u64,
    replacement: &[u8],
) -> Result<(), EngineError> {
    let mut last_error = None;
    for attempt in 0..=EXTRACT_FILE_CREATE_RETRIES {
        let result = (|| {
            let mut file = fs::OpenOptions::new().write(true).open(app_asar)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(replacement)?;
            file.flush()?;
            Ok::<(), io::Error>(())
        })();
        match result {
            Ok(()) => {
                refresh_asar_file_integrity(app_asar, offset, replacement.len())?;
                return Ok(());
            }
            Err(error)
                if attempt < EXTRACT_FILE_CREATE_RETRIES
                    && matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::WouldBlock
                    ) =>
            {
                last_error = Some(error);
                thread::sleep(extraction_file_retry_delay(attempt));
            }
            Err(error) => {
                return Err(io_err("write Codex app.asar portable startup patch", error));
            }
        }
    }
    Err(io_err(
        "write Codex app.asar portable startup patch",
        last_error.expect("retry loop must retain the last error"),
    ))
}

fn patch_first_fixed_width_call(
    scan: &mut AsarPatchScan<'_>,
    call: &[u8],
    replacement_prefix: &[u8],
    label: &str,
) -> Result<bool, EngineError> {
    let Some(offset) = scan.find(call) else {
        return Ok(false);
    };
    if replacement_prefix.len() > call.len() {
        return Err(EngineError::Msix(format!(
            "portable Codex startup patch for {label} is wider than the original call"
        )));
    }
    let mut replacement = vec![b' '; call.len()];
    replacement[..replacement_prefix.len()].copy_from_slice(replacement_prefix);
    scan.patch(offset, &replacement)?;
    log::info!(
        "portable Codex startup compatibility patch applied path={} offset={} reason={label}",
        scan.path.display(),
        offset
    );
    Ok(true)
}

fn patch_all_fixed_width_calls(
    scan: &mut AsarPatchScan<'_>,
    call: &[u8],
    replacement_prefix: &[u8],
    label: &str,
) -> Result<usize, EngineError> {
    if replacement_prefix.len() > call.len() {
        return Err(EngineError::Msix(format!(
            "portable Codex startup patch for {label} is wider than the original call"
        )));
    }
    let replacement = fixed_width_patch_bytes(call, replacement_prefix);
    let mut patched = 0usize;
    while let Some(offset) = scan.find(call) {
        scan.patch(offset, &replacement)?;
        patched += 1;
        log::info!(
            "portable Codex startup compatibility patch applied path={} offset={} reason={label}",
            scan.path.display(),
            offset
        );
    }
    Ok(patched)
}

const STARTUP_ASAR_PATCHES: &[(&[u8], &[u8], &str)] = &[
    (
        CODEX_ASAR_CUA_HELPER_RESOLVER_CALL,
        CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT,
        "native-pipe-cua-helper-resolver",
    ),
    (
        CODEX_ASAR_CUA_NOTIFY_UNWRAP_CALL,
        CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT,
        "native-pipe-cua-notify-unwrap",
    ),
    (
        CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_CALL,
        CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT,
        "feature-state-publish-browser-gate",
    ),
];

const USB_STARTUP_ASAR_PATCHES: &[(&[u8], &[u8], &str)] = &[
    (
        CODEX_ASAR_USB_UI_MCP_DISCOVERY_CALL,
        CODEX_ASAR_USB_UI_MCP_DISCOVERY_REPLACEMENT,
        "usb-ui-mcp-discovery-await-reconcile",
    ),
    (
        CODEX_ASAR_USB_MCP_DISCOVERY_SYNC_CALL,
        CODEX_ASAR_USB_MCP_DISCOVERY_SYNC_REPLACEMENT,
        "usb-mcp-discovery-await-reconcile",
    ),
    (
        CODEX_ASAR_USB_DURABLE_LOGIN_CLASSIFY_CALL,
        CODEX_ASAR_USB_DURABLE_LOGIN_CLASSIFY_REPLACEMENT,
        "usb-durable-login-error-classification",
    ),
    (
        CODEX_ASAR_USB_DURABLE_LOGIN_RECONNECT_CALL,
        CODEX_ASAR_USB_DURABLE_LOGIN_RECONNECT_REPLACEMENT,
        "usb-durable-login-reconnect-pause",
    ),
    (
        CODEX_ASAR_USB_GATE_DIAGNOSTIC_LOG_CALL,
        CODEX_ASAR_USB_GATE_DIAGNOSTIC_LOG_REPLACEMENT,
        "usb-gate-source-v1",
    ),
    (
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_V2_HOOK,
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_V3_HOOK,
        "usb-sdk-stage-scope-repair-v3",
    ),
    (
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_V2,
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_REPLACEMENT,
        "usb-sdk-stage-writer-repair-v3",
    ),
    (
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_CALL,
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_REPLACEMENT,
        "usb-sdk-stage-markers-v3",
    ),
    (
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_CALL,
        CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_REPLACEMENT,
        "usb-sdk-stage-writer-v3",
    ),
    (
        CODEX_ASAR_USB_EMPTY_INIT_REFRESH_CALL,
        CODEX_ASAR_USB_EMPTY_INIT_REFRESH_REPLACEMENT,
        "usb-sdk-empty-initial-values-refresh-v1",
    ),
    (
        CODEX_ASAR_WORK_ROUTE_MODE_CALL,
        CODEX_ASAR_WORK_ROUTE_MODE_REPLACEMENT,
        "usb-404token-work-route-mode",
    ),
    (
        CODEX_ASAR_ONBOARDING_DETAIL_MODE_CALL,
        CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT,
        "usb-onboarding-default-detail-mode",
    ),
];

const CONSOLE_ASAR_PATCH_SENTINELS: &[&[u8]] = &[
    CODEX_ASAR_CONSOLE_SPAWN_SENTINEL,
    CODEX_ASAR_CONSOLE_SPAWN_CWD_SENTINEL,
    CODEX_ASAR_GENERIC_SPAWN_SENTINEL,
];

fn versioned_usb_patches(version: Option<&str>) -> &'static [(&'static [u8], &'static [u8], &'static str)] {
    if version.is_some_and(runtime_261117::supports) {
        runtime_261117::PATCHES
    } else if use_structural_notify(version) {
        runtime_261120::PATCHES
    } else {
        runtime_261111::PATCHES
    }
}

fn use_structural_notify(version: Option<&str>) -> bool {
    version.is_some_and(|v| {
        // Older releases retain their original adapters, including 26.1016.
        let mut parts = v.split('.');
        let generation = parts.next().and_then(|s| s.parse::<u32>().ok());
        let train = parts.next().and_then(|s| s.parse::<u32>().ok());
        generation.zip(train).is_some_and(|n| n >= (26, 1120))
    })
}

fn startup_fixed_width_patches(
    usb: bool, version: Option<&str>,
) -> impl Iterator<Item = &'static (&'static [u8], &'static [u8], &'static str)> {
    let usb_patches = if usb {
        [
            versioned_usb_patches(version),
            CODEX_ASAR_USB_IAB_VISIBILITY_PATCHES,
            USB_STARTUP_ASAR_PATCHES,
        ]
    } else {
        [&[][..]; 3]
    };
    STARTUP_ASAR_PATCHES
        .iter()
        .chain(usb_patches.into_iter().flatten())
}

// All original and applied startup probe locations in the 26.1111.21308
// distribution. Unknown layouts use the existing full-archive scan.
fn startup_member_ranges(path: &Path) -> Option<Vec<Range<u64>>> {
    use crate::app_version::{
        asar_entry_offset, asar_entry_size, find_asar_entry, read_asar_header,
    };
    const MEMBERS: &[(&str, u64)] = &[
        (
            ".vite/build/early-bootstrap-331-29198f5b57adf59a.js",
            5619467,
        ),
        (
            ".vite/build/early-bootstrap-631-cdfc1944212b0139.js",
            1387000,
        ),
        (
            ".vite/build/early-bootstrap-824-ffc2ffee98291049.js",
            290196,
        ),
        (".vite/build/early-bootstrap.js", 600014),
        ("webview/assets/async/184348.785cd418c1.js", 246956),
        ("webview/assets/async/360659.6208f19229.js", 334242),
        ("webview/assets/async/907538.0572f09d40.js", 8405699),
    ];
    let (file, header, base) = read_asar_header(fs::File::open(path).ok()?).ok()?;
    let len = file.metadata().ok()?.len();
    let mut ranges = Vec::with_capacity(MEMBERS.len());
    for &(name, size) in MEMBERS {
        let components: Vec<_> = name.split('/').collect();
        let entry = find_asar_entry(&header, &components)?;
        if asar_entry_size(entry)? != size {
            return None;
        }
        let start = base.checked_add(asar_entry_offset(entry)?)?;
        let end = start.checked_add(size)?;
        if end > len {
            return None;
        }
        ranges.push(start..end);
    }
    ranges.sort_unstable_by_key(|r| r.start);
    if ranges.windows(2).any(|w| w[0].end > w[1].start) {
        return None;
    }
    Some(ranges)
}

fn startup_asar_scan<'a>(
    path: &'a Path,
    usb: bool,
    chinese: bool,
    version: Option<&str>,
    staging: bool,
) -> Result<AsarPatchScan<'a>, EngineError> {
    let mut patterns = vec![
        CODEX_ASAR_UPDATER_MARKER,
        CODEX_ASAR_UPDATER_PATCH_PREFIX,
        CODEX_ASAR_PACKAGE_FAMILY_CALL,
        CODEX_ASAR_PACKAGE_FAMILY_PATCH_PREFIX,
        CODEX_ASAR_NATIVE_PACKAGE_FAMILY_CALL,
        CODEX_ASAR_NATIVE_PACKAGE_FAMILY_PATCH_PREFIX,
    ];
    patterns.extend(CODEX_ASAR_UPDATER_CALLS);
    patterns.extend(CONSOLE_ASAR_PATCH_SENTINELS);
    patterns.extend(
        CODEX_ASAR_CONSOLE_SPAWN_CALLS
            .iter()
            .chain(CODEX_ASAR_GENERIC_SPAWN_CALLS)
            .map(|&(call, _)| call),
    );
    patterns.extend(startup_fixed_width_patches(usb, version).map(|&(call, _, _)| call));
    if usb && use_structural_notify(version) {
        patterns.push(runtime_261120::NOTIFY_READY);
        if staging { patterns.push(runtime_261120::NOTIFY_START); }
    }
    if usb && staging && version == Some("26.1120.50957") {
        for &(original, applied, _) in runtime_261120::STAGED_FEATURE_PATCHES {
            patterns.extend([original, applied]);
        }
    }
    if usb {
        // Only required patches use the replacement as evidence of compatibility.
        patterns.extend(
            versioned_usb_patches(version)
                .iter()
                .chain(CODEX_ASAR_USB_IAB_VISIBILITY_PATCHES)
                .map(|&(_, replacement, _)| replacement),
        );
        patterns.extend([
            CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT,
            CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT,
        ]);
    }
    if chinese {
        patterns.extend(
            CODEX_ASAR_I18N_CALLS
                .iter()
                .flat_map(|&(call, replacement)| [call, replacement]),
        );
    }
    let ranges = if usb && version == Some("26.1111.21308") { startup_member_ranges(path) } else { None };
    AsarPatchScan::read_ranges(path, patterns, ranges)
}

fn replace_once_in_member(member: &mut Vec<u8>, call: &[u8], replacement: &[u8]) -> bool {
    let Some(offset) = memchr::memmem::find(member, call) else {
        return false;
    };
    if memchr::memmem::find(&member[offset + call.len()..], call).is_some() {
        return false;
    }
    member.splice(offset..offset + call.len(), replacement.iter().copied());
    true
}


fn fixed_width_patch_bytes(call: &[u8], replacement_prefix: &[u8]) -> Vec<u8> {
    let mut replacement = vec![b' '; call.len()];
    replacement[..replacement_prefix.len()].copy_from_slice(replacement_prefix);
    replacement
}

fn patch_codex_console_spawn(scan: &mut AsarPatchScan<'_>) -> Result<bool, EngineError> {
    let mut edits = Vec::<(u64, Vec<u8>, &'static str)>::new();
    for (label, calls) in [
        ("app-server-console-window", CODEX_ASAR_CONSOLE_SPAWN_CALLS),
        (
            "generic-command-console-window",
            CODEX_ASAR_GENERIC_SPAWN_CALLS,
        ),
    ] {
        for (call, replacement) in calls {
            if replacement.len() > call.len() {
                return Err(EngineError::Msix(
                    "portable Codex console patch is wider than the original call".to_string(),
                ));
            }
            let mut search_from = 0;
            for &offset in scan.offsets(call) {
                if offset < search_from {
                    continue;
                }
                // Some of the shorter `env` forms are byte prefixes of the
                // newer `env,cwd` forms.  Keep the longest shape when their
                // ranges overlap; otherwise the second edit would overwrite
                // the beginning of the more specific replacement and leave
                // the cwd call unpatched.
                let overlaps_existing = edits.iter().any(|(existing_offset, existing, _)| {
                    let existing_end = existing_offset + existing.len() as u64;
                    let new_end = offset + call.len() as u64;
                    offset < existing_end && *existing_offset < new_end
                });
                if !overlaps_existing {
                    let mut fixed = vec![b' '; call.len()];
                    fixed[..replacement.len()].copy_from_slice(replacement);
                    edits.push((offset, fixed, label));
                }
                search_from = offset + call.len() as u64;
            }
        }
    }

    if !edits.is_empty() {
        for (offset, replacement, label) in edits {
            scan.patch(offset, &replacement)?;
            log::info!(
                "portable Codex startup compatibility patch applied path={} offset={} reason={label}",
                scan.path.display(),
                offset
            );
        }
        return Ok(true);
    }

    let mut has_known_patch = false;
    let mut refreshed_members: Vec<Range<u64>> = Vec::new();
    for needle in CONSOLE_ASAR_PATCH_SENTINELS {
        let mut search_from = 0;
        for &offset in scan.offsets(needle) {
            if offset < search_from {
                continue;
            }
            has_known_patch = true;
            search_from = offset + needle.len() as u64;
            if refreshed_members
                .iter()
                .any(|member| offset >= member.start && search_from <= member.end)
            {
                continue;
            }
            if let Some(target) = asar_integrity_target(scan.path, offset, needle.len())? {
                refresh_asar_integrity_target(scan.path, &target)?;
                let start = target.data_offset + target.file_offset;
                refreshed_members.push(start..start + target.file_size);
            }
        }
    }
    if !has_known_patch {
        log::warn!(
            "portable Codex console spawn did not match a known console-silence patch shape path={}",
            scan.path.display()
        );
    }
    Ok(false)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset.saturating_add(2))
        .map(|value| u16::from_le_bytes([value[0], value[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset.saturating_add(4))
        .map(|value| u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn is_regular_non_reparse_file(path: &Path) -> Result<bool, EngineError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_err("inspect Codex console sidecar", error)),
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        // FILE_ATTRIBUTE_REPARSE_POINT.  symlink_metadata() does not follow a
        // junction, but Windows still reports a reparse-point file as a
        // regular file in some filesystem configurations.
        if has_windows_reparse_attribute(metadata.file_attributes()) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(windows)]
fn has_windows_reparse_attribute(attributes: u32) -> bool {
    attributes & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
}

/// Change one known extracted Codex sidecar from Windows CUI (3) to GUI (2).
///
/// Invalid or non-PE files are left untouched because an upstream build may
/// replace a sidecar with a script/shim.  A real I/O or write failure remains
/// fatal: continuing would reintroduce the startup black-console regression
/// while reporting a successful portable preparation.
fn patch_console_subsystem_executable(path: &Path) -> Result<(bool, Option<u16>), EngineError> {
    if !is_regular_non_reparse_file(path)? {
        return Ok((false, None));
    }
    let mut file =
        fs::File::open(path).map_err(|error| io_err("open Codex console sidecar", error))?;
    let file_len = file
        .metadata()
        .map_err(|error| io_err("inspect Codex console sidecar length", error))?
        .len();
    let mut dos = [0u8; 0x40];
    if file_len >= dos.len() as u64 {
        file.read_exact(&mut dos)
            .map_err(|error| io_err("read Codex console sidecar DOS header", error))?;
    }
    if &dos[..2] != b"MZ" {
        log::warn!(
            "portable Codex sidecar is not a PE image; leaving unchanged path={}",
            path.display()
        );
        return Ok((false, None));
    }
    let nt_offset = u64::from(read_u32_le(&dos, 0x3c).expect("DOS header is fixed width"));
    const SUBSYSTEM_IN_PE_HEADER: usize = 24 + 68;
    let mut pe = [0u8; SUBSYSTEM_IN_PE_HEADER + 2];
    if nt_offset + pe.len() as u64 > file_len {
        return Ok((false, None));
    }
    file.seek(SeekFrom::Start(nt_offset))
        .and_then(|_| file.read_exact(&mut pe))
        .map_err(|error| io_err("read Codex console sidecar PE header", error))?;
    if &pe[..4] != b"PE\0\0" {
        return Ok((false, None));
    }
    let optional_size = read_u16_le(&pe, 20).unwrap_or_default();
    let optional_magic = read_u16_le(&pe, 24);
    if !matches!(optional_magic, Some(0x10b | 0x20b)) || optional_size < 70 {
        return Ok((false, None));
    }

    let subsystem = read_u16_le(&pe, SUBSYSTEM_IN_PE_HEADER).unwrap_or_default();
    drop(file);
    match subsystem {
        2 => Ok((false, Some(2))),
        3 => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(|error| {
                    io_err(&format!("open Codex console sidecar for patch {}", path.display()), error)
                })?;
            file.seek(SeekFrom::Start(nt_offset + SUBSYSTEM_IN_PE_HEADER as u64))
                .map_err(|error| io_err("seek Codex console sidecar subsystem", error))?;
            file.write_all(&2_u16.to_le_bytes())
                .map_err(|error| io_err("write Codex console sidecar subsystem", error))?;
            file.flush()
                .map_err(|error| io_err("flush Codex console sidecar subsystem", error))?;
            log::info!(
                "portable Codex console sidecar subsystem patched path={} old=3 new=2 reason=console-subsystem-suppression",
                path.display()
            );
            Ok((true, Some(2)))
        }
        other => {
            log::debug!(
                "portable Codex sidecar has unsupported PE subsystem; leaving unchanged path={} subsystem={other}",
                path.display()
            );
            Ok((false, Some(other)))
        }
    }
}

fn patch_console_subsystem_executables(
    install_root: &Path,
) -> Result<(bool, Option<u16>), EngineError> {
    let resources = install_root.join("resources");
    let mut patched = false;
    let mut cua_node_subsystem = None;
    for name in CODEX_CONSOLE_SUBSYSTEM_EXECUTABLES {
        let path = resources.join(name);
        let (sidecar_patched, subsystem) = patch_console_subsystem_executable(&path)?;
        patched |= sidecar_patched;
        if *name == "cua_node/bin/node.exe" {
            cua_node_subsystem = subsystem;
        }
    }
    Ok((patched, cua_node_subsystem))
}

fn mcp_server_mut<'a>(
    value: &'a mut serde_json::Value,
) -> Option<&'a mut serde_json::Map<String, serde_json::Value>> {
    value.get_mut("mcpServers")?.as_object_mut()
}

fn ensure_plain_directory_tree(root: &Path, target_parent: &Path) -> Result<(), EngineError> {
    let relative = target_parent
        .strip_prefix(root)
        .map_err(|_| EngineError::Install("Codex MCP 配置路径超出便携安装目录".to_string()))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current)
            .map_err(|error| io_err("inspect Codex MCP configuration directory", error))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(EngineError::Install(
                "Codex MCP 配置目录包含非普通目录，拒绝修改".to_string(),
            ));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(EngineError::Install(
                    "Codex MCP 配置目录包含 Windows 重解析点，拒绝修改".to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn replace_file_atomically(path: &Path, contents: &[u8]) -> Result<(), EngineError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mcp.json");
    let temporary = path.with_file_name(format!(
        ".{file_name}.codex-usb-{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let write_result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| io_err("create temporary Codex MCP configuration", error))?;
        file.write_all(contents)
            .and_then(|()| file.sync_all())
            .map_err(|error| io_err("write temporary Codex MCP configuration", error))?;
        drop(file);

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::{
                MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
            };
            // Rust file I/O accepts long paths, while the direct Win32 call needs
            // the extended absolute spelling. Keep the destination leaf unresolved
            // so replacing a file and creating a new journal retain their semantics.
            let absolute_temporary = fs::canonicalize(&temporary)
                .map_err(|error| io_err("resolve temporary replacement file", error))?;
            let absolute_destination = absolute_temporary.with_file_name(
                path.file_name().expect("replacement destination has a file name"),
            );
            let source: Vec<u16> = absolute_temporary.as_os_str().encode_wide().chain(Some(0)).collect();
            let destination: Vec<u16> = absolute_destination.as_os_str().encode_wide().chain(Some(0)).collect();
            let result = unsafe {
                MoveFileExW(
                    source.as_ptr(),
                    destination.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if result == 0 {
                return Err(io_err(
                    "atomically replace Codex runtime file",
                    io::Error::last_os_error(),
                ));
            }
        }
        #[cfg(not(windows))]
        fs::rename(&temporary, path)
            .map_err(|error| io_err("atomically replace Codex runtime file", error))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

fn patch_codex_cua_foreground_capture(install_root: &Path) -> Result<bool, EngineError> {
    let path = install_root.join("resources").join(CODEX_CUA_CLIENT_BASE);
    if !is_regular_non_reparse_file(&path)? {
        return Ok(false);
    }
    let original = fs::read_to_string(&path)
        .map_err(|error| io_err("read Codex CUA window client", error))?;
    // Match only the known call shape; other SDK shapes remain unchanged.
    for (call, replacement) in [
        (CODEX_CUA_CAPTURE_CALL, CODEX_CUA_CAPTURE_REPLACEMENT),
        (CODEX_CUA_CAPTURE_261111_CALL, CODEX_CUA_CAPTURE_261111_REPLACEMENT),
    ] {
        if original.matches(call).count() == 1 {
            let updated = original.replacen(call, replacement, 1);
            replace_file_atomically(&path, updated.as_bytes())?;
            log::info!("portable CUA screenshot requests now activate the selected window before capture");
            return Ok(true);
        }
    }
    Ok(false)
}

fn patch_codex_app_tools_mcp_config(
    config_root: &Path,
    runtime_root: &Path,
    cua_node_subsystem: Option<u16>,
) -> Result<bool, EngineError> {
    let path = config_root
        .join("resources")
        .join(CODEX_APP_TOOLS_MCP_CONFIG);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_err("inspect Codex App Tools MCP configuration", error)),
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(EngineError::Install(
            "Codex App Tools MCP 配置不是普通文件，拒绝修改".to_string(),
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(EngineError::Install(
                "Codex App Tools MCP 配置是 Windows 重解析点，拒绝修改".to_string(),
            ));
        }
    }
    if metadata.len() > 1024 * 1024 {
        return Err(EngineError::Install(
            "Codex App Tools MCP 配置超出安全大小上限".to_string(),
        ));
    }
    ensure_plain_directory_tree(config_root, path.parent().expect("MCP config has parent"))?;
    let original =
        fs::read(&path).map_err(|error| io_err("read Codex App Tools MCP configuration", error))?;
    let has_utf8_bom = original.starts_with(&[0xEF, 0xBB, 0xBF]);
    let json_bytes = if has_utf8_bom {
        &original[3..]
    } else {
        &original[..]
    };
    let mut config: serde_json::Value = serde_json::from_slice(json_bytes).map_err(|error| {
        EngineError::Install(format!("解析 Codex App Tools MCP 配置失败：{error}"))
    })?;
    let Some(server) = mcp_server_mut(&mut config).and_then(|servers| servers.get_mut("codex_app"))
    else {
        log::debug!("Codex App Tools MCP configuration has no codex_app server; leaving unchanged");
        return Ok(false);
    };
    let Some(server_object) = server.as_object_mut() else {
        return Err(EngineError::Install(
            "Codex App Tools MCP 服务配置格式错误".to_string(),
        ));
    };
    let command = server_object
        .get("command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let args = server_object
        .get("args")
        .and_then(serde_json::Value::as_array);

    let node_path = config_root
        .join("resources")
        .join("cua_node")
        .join("bin")
        .join("node.exe");
    let runtime_node_path = runtime_root
        .join("resources")
        .join("cua_node")
        .join("bin")
        .join("node.exe");
    let server_path = runtime_root
        .join("resources")
        .join(CODEX_APP_TOOLS_MCP_CONFIG)
        .parent()
        .expect("Codex App Tools MCP configuration has a parent")
        .join("server.mjs");
    let direct_command = runtime_node_path.to_string_lossy().into_owned();
    let direct_args = vec![serde_json::Value::String(
        server_path.to_string_lossy().into_owned(),
    )];
    let is_direct = command.eq_ignore_ascii_case(&direct_command)
        && args.is_some_and(|args| args == &direct_args);
    let is_legacy = command.eq_ignore_ascii_case(CODEX_APP_TOOLS_MCP_OLD_COMMAND)
        && args.is_some_and(|args| {
            args.len() == CODEX_APP_TOOLS_MCP_OLD_ARGS.len()
                && args
                    .iter()
                    .zip(CODEX_APP_TOOLS_MCP_OLD_ARGS)
                    .all(|(actual, expected)| actual.as_str() == Some(expected))
        });
    if !is_direct && !is_legacy {
        log::warn!("Codex App Tools MCP launcher has an unknown shape; leaving it unchanged");
        return Ok(false);
    }

    if !is_regular_non_reparse_file(&node_path)? || cua_node_subsystem != Some(2) {
        return Err(EngineError::Install(
            "Codex App Tools MCP 隐藏控制台启动器未通过 PE 校验，拒绝保留会弹出控制台的启动方式"
                .to_string(),
        ));
    }
    if is_direct {
        return Ok(false);
    }

    server_object.insert(
        "command".to_string(),
        serde_json::Value::String(direct_command),
    );
    server_object.insert("args".to_string(), serde_json::Value::Array(direct_args));
    let mut serialized = serde_json::to_vec_pretty(&config).map_err(|error| {
        EngineError::Install(format!("序列化 Codex App Tools MCP 配置失败：{error}"))
    })?;
    if has_utf8_bom {
        serialized.splice(0..0, [0xEF, 0xBB, 0xBF]);
    }
    serialized.push(b'\n');
    replace_file_atomically(&path, &serialized)?;
    log::info!("portable Codex App Tools MCP launcher switched from cmd.exe to bundled GUI Node");
    Ok(true)
}

/// Required USB consumers must have either a supported input or an applied
/// patch. A window surviving startup cannot establish CUA/IAB compatibility.
fn validate_required_usb_runtime_patches(
    install_root: &Path,
    scan: Option<&AsarPatchScan<'_>>,
    version: &str,
    require_applied: bool,
) -> Result<(), EngineError> {
    let incompatible = |label: &str| {
        EngineError::RuntimeCompatibility(format!(
            "版本 {version} 的必要补丁未{}：{label}；未完成 USB 兼容适配，请使用兼容的管理器",
            if require_applied { "生效" } else { "匹配" },
        ))
    };
    let Some(scan) = scan else {
        return Err(incompatible("app.asar"));
    };
    let mut legacy = CODEX_ASAR_USB_IAB_VISIBILITY_PATCHES.to_vec();
    legacy.extend([
        (
            CODEX_ASAR_CUA_HELPER_RESOLVER_CALL,
            CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT,
            "cua-helper-resolver",
        ),
        (
            CODEX_ASAR_CUA_NOTIFY_UNWRAP_CALL,
            CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT,
            "cua-notify-unwrap",
        ),
    ]);
    // Each row represents an existing consumer needed for the accepted USB
    // behavior. Alternate old entries are migrations of already-patched files.
    let groups: &[(&str, &[&str])] = &[
        ("cua-helper-resolver", &["cua-helper-resolver"]),
        ("cua-notify-unwrap", &["cua-notify-unwrap"]),
        ("iab-command-await", &["iab-visibility-command-await"]),
        ("iab-host-return", &["iab-visibility-host-return"]),
        (
            "iab-rendered-state-waiter",
            &["iab-visibility-existing-waiter"],
        ),
        (
            "iab-delegate-rendered-state",
            &["iab-visibility-forward-wait-flag"],
        ),
        (
            "iab-delegate-rendered-state",
            &[
                "iab-visibility-wait-for-state",
                "iab-visibility-confirm-rendered-state",
            ],
        ),
        (
            "iab-delegate-rendered-state",
            &[
                "iab-visibility-explicit-panel-selection",
                "iab-visibility-show-owner-window",
            ],
        ),
        (
            "iab-explicit-route-selection",
            &["iab-visibility-explicit-route-selection"],
        ),
    ];
    let structural = use_structural_notify(Some(version));
    let exact_layout = runtime_261117::supports(version) || structural;
    let versioned = versioned_usb_patches(Some(version));
    for (label, old_labels) in groups {
        if structural && *label == "cua-notify-unwrap" {
            if scan.offsets(runtime_261120::NOTIFY_READY).len() != 1 {
                return Err(incompatible(label));
            }
            continue;
        }
        let mut candidates: Vec<_> = legacy
            .iter()
            .filter(|(_, _, name)| !exact_layout && old_labels.contains(name))
            .collect();
        let newer = versioned.iter().filter(|(_, _, name)| name == label);
        if version == "26.1111.21308" {
            candidates.splice(0..0, newer);
        } else {
            candidates.extend(newer);
        }
        let mut found = false;
        for (call, replacement, _) in candidates {
            if (!require_applied && scan.find(call).is_some()) || scan.find(replacement).is_some() {
                found = true;
                break;
            }
        }
        if !found {
            return Err(incompatible(label));
        }
    }
    if version == "26.1111.21308" || exact_layout {
        for required in ["bootstrap-appdata", "onboarding-default-detail-mode"] {
            let (before, after, label) = versioned
                .iter()
                .find(|(_, _, label)| *label == required)
                .expect("known version-specific patch");
            let applied = scan.find(after).is_some();
            let original = !require_applied && scan.find(before).is_some();
            if !applied && !original {
                return Err(incompatible(label));
            }
        }
    }
    let client = install_root.join("resources").join(CODEX_CUA_CLIENT_BASE);
    if !client.is_file() {
        return Err(incompatible("CUA window client"));
    }
    let client = fs::read_to_string(client).map_err(|e| io_err("read USB CUA capture patch", e))?;
    let supported = [
        (CODEX_CUA_CAPTURE_CALL, CODEX_CUA_CAPTURE_REPLACEMENT),
        (
            CODEX_CUA_CAPTURE_261111_CALL,
            CODEX_CUA_CAPTURE_261111_REPLACEMENT,
        ),
    ]
    .iter()
    .any(|(before, after)| {
        client.matches(after).count() == 1
            || (!require_applied && client.matches(before).count() == 1)
    });
    if !supported {
        return Err(incompatible("CUA screenshot activation"));
    }
    Ok(())
}

/// Apply portable startup compatibility. USB callers additionally require the
/// accepted CUA/IAB shapes; ordinary portable callers retain best-effort edits.
pub fn ensure_portable_codex_startup_compatibility(
    install_root: &Path,
) -> Result<bool, EngineError> {
    ensure_portable_codex_startup_compatibility_with_usb_integrity_mode(install_root, false)
}

pub(crate) fn ensure_portable_codex_startup_compatibility_with_usb_integrity_mode(
    install_root: &Path,
    usb_integrity_transaction: bool,
) -> Result<bool, EngineError> {
    prepare_portable_codex_launch(install_root, None, usb_integrity_transaction)
}

pub(crate) fn prepare_portable_codex_launch(
    install_root: &Path,
    locale: Option<&str>,
    usb_integrity_transaction: bool,
) -> Result<bool, EngineError> {
    ensure_portable_codex_startup_compatibility_with_runtime_root(
        install_root,
        install_root,
        locale,
        usb_integrity_transaction,
        false,
    )
}

fn prepare_staged_notify(scan: &mut AsarPatchScan<'_>) -> Result<bool, EngineError> {
    use runtime_261120::{NOTIFY_READY, NOTIFY_START};
    let (offset, already_applied) = match (scan.offsets(NOTIFY_START), scan.offsets(NOTIFY_READY)) {
        ([], [offset]) => (*offset, true),
        ([offset], []) => (*offset, false),
        _ => return Err(EngineError::RuntimeCompatibility(
            "cua-notify-unwrap: expected one USB notification handler in staged app.asar".into())),
    };
    let start = offset.saturating_sub(2048);
    let mut file = fs::File::open(scan.path).map_err(|e| io_err("open USB notification handler", e))?;
    file.seek(SeekFrom::Start(start)).map_err(|e| io_err("seek USB notification handler", e))?;
    let mut bytes = Vec::new();
    file.take(offset - start + 512).read_to_end(&mut bytes).map_err(|e| io_err("read USB notification handler", e))?;
    let (context, body) = bytes.split_at_checked((offset - start) as usize)
        .ok_or_else(|| io_err("read complete USB notification handler", io::ErrorKind::UnexpectedEof))?;
    if already_applied {
        if runtime_261120::is_applied_notify(body) { return Ok(false); }
        return Err(EngineError::RuntimeCompatibility("cua-notify-unwrap: incomplete applied handler".into()));
    }
    let len = runtime_261120::notify_prefix_len(&String::from_utf8_lossy(context), &String::from_utf8_lossy(body))
        .filter(|&len| len >= NOTIFY_READY.len())
        .ok_or_else(|| EngineError::RuntimeCompatibility("cua-notify-unwrap: unrecognized notification handler or bindings".into()))?;
    scan.patch(offset, &fixed_width_patch_bytes(&body[..len], NOTIFY_READY))?;
    Ok(true)
}

fn ensure_portable_codex_startup_compatibility_with_runtime_root(
    install_root: &Path,
    runtime_root: &Path,
    locale: Option<&str>,
    usb_integrity_transaction: bool,
    staging: bool,
) -> Result<bool, EngineError> {
    let app_asar = install_root.join("resources/app.asar");
    let chinese = requests_chinese_codex_locale(locale);
    let version = usb_integrity_transaction.then(|| {
        read_codex_app_version_from_install_root(install_root).unwrap_or_else(|| "unknown".into())
    });
    let mut scan = app_asar
        .is_file()
        .then(|| startup_asar_scan(&app_asar, usb_integrity_transaction, chinese, version.as_deref(), staging))
        .transpose()?;
    let mut patched = false;
    if staging && use_structural_notify(version.as_deref()) {
        if let Some(scan) = scan.as_mut() { patched = prepare_staged_notify(scan)?; }
    }
    if staging && version.as_deref() == Some("26.1120.50957") {
        if let Some(scan) = scan.as_mut() {
            for &(original, applied, label) in runtime_261120::STAGED_FEATURE_PATCHES {
                match (scan.offsets(original), scan.offsets(applied)) {
                    ([_], []) => patched |= patch_first_fixed_width_call(scan, original, applied, label)?,
                    ([], [_]) => (),
                    _ => return Err(EngineError::RuntimeCompatibility(format!("{label}: expected one staged match"))),
                }
            }
        }
    }
    if let Some(version) = &version {
        validate_required_usb_runtime_patches(install_root, scan.as_ref(), version, false)?;
    }

    patched |= ensure_portable_codex_startup_compatibility_inner(
        install_root,
        runtime_root,
        usb_integrity_transaction,
        version.as_deref(),
        scan.as_mut(),
    )?;
    if let Some(version) = &version {
        validate_required_usb_runtime_patches(install_root, scan.as_ref(), version, true)?;
    }
    if chinese {
        if let Some(scan) = scan.as_mut() {
            patched |= patch_codex_i18n(scan)?;
        }
    }
    let integrity_patched =
        refresh_embedded_asar_integrity(install_root, usb_integrity_transaction)?;
    Ok(patched || integrity_patched)
}

fn ensure_portable_codex_startup_compatibility_inner(
    install_root: &Path,
    runtime_root: &Path,
    usb_integrity_transaction: bool,
    version: Option<&str>,
    scan: Option<&mut AsarPatchScan<'_>>,
) -> Result<bool, EngineError> {
    // The executable edit complements the ASAR `windowsHide` patch.  Both
    // run before the first portable launch and remain safe to repeat after an
    // in-place update or a manager restart.
    let (mut patched, cua_node_subsystem) = patch_console_subsystem_executables(install_root)?;
    patched |= patch_codex_app_tools_mcp_config(install_root, runtime_root, cua_node_subsystem)?;
    if usb_integrity_transaction {
        patched |= patch_codex_cua_foreground_capture(install_root)?;
    }
    let Some(scan) = scan else {
        return Ok(patched);
    };

    // This patch is independent from the unpackaged-MSIX updater patch below:
    // newer Codex builds can change or remove the updater bootstrap while the
    // app-server spawn remains the source of a visible console window.
    patched |= patch_codex_console_spawn(scan)?;
    for (call, replacement, label) in startup_fixed_width_patches(usb_integrity_transaction, version) {
        patched |= patch_all_fixed_width_calls(scan, call, replacement, label)? > 0;
    }

    // Only touch a Codex archive that actually contains the package-identity
    // updater.  This keeps the patch scoped to the known failure mechanism.
    if scan.find(CODEX_ASAR_UPDATER_MARKER).is_none() {
        return Ok(patched);
    }

    // Current updater bundles call the package-identity native add-on twice.
    // Replace every exact call with an empty string so `.trim()` remains safe
    // and the updater follows its existing unsupported-package early return.
    // This avoids guessing a minified initializer name or touching unrelated
    // updater code, while preserving every ASAR offset.
    if let Some(offset) = scan.find(CODEX_ASAR_NATIVE_PACKAGE_FAMILY_PATCH_PREFIX) {
        refresh_asar_file_integrity(
            scan.path,
            offset,
            CODEX_ASAR_NATIVE_PACKAGE_FAMILY_PATCH_PREFIX.len(),
        )?;
        return Ok(patched);
    }
    let native_calls_patched = patch_all_fixed_width_calls(
        scan,
        CODEX_ASAR_NATIVE_PACKAGE_FAMILY_CALL,
        CODEX_ASAR_NATIVE_PACKAGE_FAMILY_PATCH_PREFIX,
        "unpackaged-native-package-family-query",
    )?;
    if native_calls_patched > 0 {
        return Ok(true);
    }

    if let Some(offset) = scan.find(CODEX_ASAR_PACKAGE_FAMILY_PATCH_PREFIX) {
        refresh_asar_file_integrity(
            scan.path,
            offset,
            CODEX_ASAR_PACKAGE_FAMILY_PATCH_PREFIX.len(),
        )?;
        return Ok(patched);
    }

    let updater_patched = patch_first_fixed_width_call(
        scan,
        CODEX_ASAR_PACKAGE_FAMILY_CALL,
        CODEX_ASAR_PACKAGE_FAMILY_PATCH_PREFIX,
        "unpackaged-msix-package-family-query",
    )?;
    patched |= updater_patched;

    // The unguarded bootstrap query is the failure that prevents an unpackaged
    // Codex process from reaching its main window. Once it is repaired there
    // is no reason to change the optional older updater initializer.
    // Do not use the aggregate `patched` value here. Console-spawn, locale,
    // or executable-subsystem edits are independent from this updater fix;
    // an unrelated earlier edit must not skip the package-dependent bootstrap.
    if updater_patched {
        return Ok(true);
    }

    if let Some(offset) = scan.find(CODEX_ASAR_UPDATER_PATCH_PREFIX) {
        refresh_asar_file_integrity(scan.path, offset, CODEX_ASAR_UPDATER_PATCH_PREFIX.len())?;
        return Ok(patched);
    }

    let updater_call = CODEX_ASAR_UPDATER_CALLS
        .iter()
        .find_map(|call| scan.find(call).map(|offset| (offset, call.len())));
    let Some((offset, call_len)) = updater_call else {
        log::warn!(
            "portable Codex package-identity updater marker is present but the expected bootstrap call was not found path={}",
            scan.path.display()
        );
        return Ok(patched);
    };

    if call_len < CODEX_ASAR_UPDATER_PATCH_PREFIX.len() {
        return Err(EngineError::Msix(
            "portable Codex startup patch has an invalid fixed-width replacement".to_string(),
        ));
    }
    let mut replacement = vec![b' '; call_len];
    replacement[..CODEX_ASAR_UPDATER_PATCH_PREFIX.len()]
        .copy_from_slice(CODEX_ASAR_UPDATER_PATCH_PREFIX);
    scan.patch(offset, &replacement)?;
    patched = true;
    log::info!(
        "portable Codex startup compatibility patch applied path={} offset={} reason=unpackaged-msix-updater",
        scan.path.display(),
        offset
    );
    Ok(patched)
}

/// Enable Codex's bundled webview translations for a Chinese launch.
///
/// Upstream desktop builds have shipped the `zh-CN` resources while using a
/// false local fallback for the remote `enable_i18n` flag.  That leaves the
/// complete UI in English when the machine cannot fetch the feature config.
/// The USB launcher owns the extracted payload, so it can safely flip that
/// boolean with the same fixed-width, idempotent ASAR edit used by the
/// unpackaged MSIX compatibility fix.  A build with a different bundle shape
/// is left untouched and continues to launch in its native fallback language.
pub fn ensure_portable_codex_locale_compatibility(
    install_root: &Path,
    locale: Option<&str>,
    usb_integrity_transaction: bool,
) -> Result<bool, EngineError> {
    if !requests_chinese_codex_locale(locale) {
        return Ok(false);
    }
    let app_asar = install_root.join("resources").join("app.asar");
    if !app_asar.is_file() {
        return Ok(false);
    }
    let patterns = CODEX_ASAR_I18N_CALLS
        .iter()
        .flat_map(|&(call, replacement)| [call, replacement])
        .collect();
    let mut scan = AsarPatchScan::read(&app_asar, patterns)?;
    let patched = patch_codex_i18n(&mut scan)?;
    let integrity_patched =
        refresh_embedded_asar_integrity(install_root, usb_integrity_transaction)?;
    Ok(patched || integrity_patched)
}

fn patch_codex_i18n(scan: &mut AsarPatchScan<'_>) -> Result<bool, EngineError> {
    for (call, replacement) in CODEX_ASAR_I18N_CALLS {
        if call.len() != replacement.len() {
            return Err(EngineError::Msix(
                "portable Codex i18n patch changed ASAR width".to_string(),
            ));
        }
        if patch_first_fixed_width_call(scan, call, replacement, "bundled-i18n-default-fallback")? {
            return Ok(true);
        }
        if let Some(offset) = scan.find(replacement) {
            refresh_asar_file_integrity(scan.path, offset, replacement.len())?;
            return Ok(false);
        }
    }

    log::warn!(
        "portable Codex Chinese locale requested but no compatible enable_i18n fallback was found path={}",
        scan.path.display()
    );
    Ok(false)
}

fn extraction_file_retry_delay(attempt: usize) -> Duration {
    // Security tools and indexers can briefly hold a newly-created file. Keep
    // this finite and short: a real ACL denial must still surface promptly.
    Duration::from_millis(match attempt {
        0 => 100,
        1 => 250,
        _ => 500,
    })
}

fn create_extracted_file(path: &Path) -> Result<fs::File, EngineError> {
    let mut last_error = None;
    for attempt in 0..=EXTRACT_FILE_CREATE_RETRIES {
        match fs::File::create(path) {
            Ok(file) => return Ok(file),
            Err(error)
                if attempt < EXTRACT_FILE_CREATE_RETRIES
                    && matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::WouldBlock
                    ) =>
            {
                log::warn!(
                    "portable extraction file create retry path={} attempt={} error={error}",
                    path.display(),
                    attempt + 1
                );
                last_error = Some(error);
                std::thread::sleep(extraction_file_retry_delay(attempt));
            }
            Err(error) => {
                return Err(io_err(
                    &format!("create extracted file {}", path.display()),
                    error,
                ));
            }
        }
    }
    Err(io_err(
        &format!("create extracted file {}", path.display()),
        last_error.expect("retry loop must retain the last error"),
    ))
}

fn cleanup_portable_work_dir(work_dir: &Path) -> Result<(), EngineError> {
    match fs::remove_dir_all(work_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_err("remove portable staging operation", error)),
    }
    let Some(staging_root) = work_dir.parent().filter(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == ".codex-app-manager-staging")
    }) else {
        return Ok(());
    };
    // Never recurse into the shared staging parent. Removing it only when it
    // is empty preserves another authenticated operation/recovery directory.
    match fs::remove_dir(staging_root) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(io_err("remove empty portable staging root", error)),
    }
}

// Directory replacement can briefly race process teardown, Windows Defender,
// or another file scanner even after every managed process has exited. Retry
// only the Windows errors that describe transient handle/lock contention; all
// other failures still return immediately.
const WINDOWS_FS_RETRY_DELAYS_MS: [u64; 8] = [50, 100, 200, 400, 800, 1_600, 2_500, 5_000];

// Uninstall may race a scanner that keeps portable payload files open for
// longer than directory replacement normally does. Give only uninstall a
// bounded ~30 second retry window before surfacing the lock.
const WINDOWS_UNINSTALL_RETRY_DELAYS_MS: [u64; 12] = [
    50, 100, 200, 400, 800, 1_600, 2_500, 5_000, 5_000, 5_000, 5_000, 5_000,
];

fn is_transient_windows_fs_error(err: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    #[cfg(any(windows, test))]
    {
        matches!(err.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(any(windows, test)))]
    {
        let _ = err;
        false
    }
}

fn filesystem_operation_with_retry<F, S>(
    operation: &str,
    source: &Path,
    destination: Option<&Path>,
    mut action: F,
    mut sleep: S,
) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
    S: FnMut(Duration),
{
    let destination_text = destination
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "none".to_string());
    let mut attempt = 1usize;
    loop {
        match action() {
            Ok(()) => {
                if attempt > 1 {
                    log::info!(
                        "portable filesystem operation succeeded after retry operation={operation} attempts={attempt} source={} destination={destination_text}",
                        source.display()
                    );
                }
                return Ok(());
            }
            Err(err) => {
                let retryable = is_transient_windows_fs_error(&err);
                let next_delay = WINDOWS_FS_RETRY_DELAYS_MS.get(attempt - 1).copied();
                let retry_delay = if retryable { next_delay } else { None };
                if let Some(delay_ms) = retry_delay {
                    log::warn!(
                        "portable filesystem operation temporarily blocked operation={operation} attempt={attempt} raw_os_error={:?} source_exists={} destination_exists={} source={} destination={destination_text} error={err}; retrying_in_ms={delay_ms}",
                        err.raw_os_error(),
                        source.exists(),
                        destination.is_some_and(Path::exists),
                        source.display()
                    );
                    sleep(Duration::from_millis(delay_ms));
                    attempt += 1;
                    continue;
                }

                log::error!(
                    "portable filesystem operation failed operation={operation} attempts={attempt} retryable={retryable} raw_os_error={:?} source_exists={} destination_exists={} source={} destination={destination_text} error={err}",
                    err.raw_os_error(),
                    source.exists(),
                    destination.is_some_and(Path::exists),
                    source.display()
                );
                return Err(err);
            }
        }
    }
}

fn rename_with_retry<F, S>(
    operation: &str,
    from: &Path,
    to: &Path,
    rename: F,
    sleep: S,
) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
    S: FnMut(Duration),
{
    filesystem_operation_with_retry(operation, from, Some(to), rename, sleep)
}

/// Rename a portable-install directory, retrying only transient Windows lock
/// errors with the same bounded backoff used by the real install swap.
pub fn rename_directory_with_retry(operation: &str, from: &Path, to: &Path) -> io::Result<()> {
    rename_with_retry(operation, from, to, || fs::rename(from, to), thread::sleep)
}

/// Remove a portable-install directory with bounded retries for transient
/// Windows scanner/handle contention.
pub fn remove_directory_all_with_retry(operation: &str, path: &Path) -> io::Result<()> {
    filesystem_operation_with_retry(
        operation,
        path,
        None,
        || fs::remove_dir_all(path),
        thread::sleep,
    )
}

/// Remove a known manager-owned path without following a symbolic link. The
/// install tree and Start Menu shortcut can be held briefly by the shell or a
/// scanner after the Codex process has exited, so use the same bounded retry
/// policy as the install swap and verify that the path is really gone.
fn remove_path_with_retry(operation: &str, path: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let remove = || {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            fs::remove_file(path)
        } else {
            fs::remove_dir_all(path)
        }
    };
    filesystem_operation_with_retry(operation, path, None, remove, thread::sleep)?;
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("path still exists after removal: {}", path.display()),
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(true)
}

fn sharing_violation_retry<F, R, S>(
    mut action: F,
    mut recover_install_processes: R,
    mut sleep: S,
) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
    R: FnMut() -> io::Result<()>,
    S: FnMut(Duration),
{
    let mut recovered_processes = false;
    for attempt in 0..=WINDOWS_UNINSTALL_RETRY_DELAYS_MS.len() {
        match action() {
            Ok(()) => return Ok(()),
            Err(error) if is_transient_windows_fs_error(&error) => {
                // Only ERROR_SHARING_VIOLATION (32) triggers process recovery.
                // Access denied (5) and lock violation (33) retain the former
                // bounded backoff behavior without closing Codex processes.
                if error.raw_os_error() == Some(32) && !recovered_processes {
                    recover_install_processes().map_err(|recovery_error| {
                        io::Error::new(
                            io::ErrorKind::Other,
                            format!("sharing-violation recovery failed: {recovery_error}"),
                        )
                    })?;
                    recovered_processes = true;
                }
                let Some(delay_ms) = WINDOWS_UNINSTALL_RETRY_DELAYS_MS.get(attempt).copied() else {
                    return Err(error);
                };
                log::warn!(
                    "portable uninstall transient filesystem error attempt={} retry_budget={} raw_os_error={:?} retrying_in_ms={delay_ms}",
                    attempt + 1,
                    WINDOWS_UNINSTALL_RETRY_DELAYS_MS.len(),
                    error.raw_os_error()
                );
                sleep(Duration::from_millis(delay_ms));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("bounded sharing-violation retry loop always returns")
}

fn remove_install_path_with_process_recovery(path: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let remove = || {
        let result = if metadata.file_type().is_symlink() || !metadata.is_dir() {
            fs::remove_file(path)
        } else {
            fs::remove_dir_all(path)
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    };
    sharing_violation_retry(
        remove,
        || {
            let running = crate::windows_process::processes_running_for_root(path)
                .map_err(|error| io::Error::new(io::ErrorKind::Other, error.to_string()))?;
            if running {
                log::warn!(
                    "portable uninstall sharing violation found managed processes under install root; requesting close path={}",
                    path.display()
                );
                crate::windows_process::close_processes_for_root(2, path)
                    .map_err(|error| io::Error::new(io::ErrorKind::Other, error.to_string()))?;
            } else {
                log::warn!(
                    "portable uninstall sharing violation has no matching managed process; retrying filesystem cleanup path={}",
                    path.display()
                );
            }
            Ok(())
        },
        thread::sleep,
    )?;
    match fs::symlink_metadata(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::Other,
            format!("path still exists after removal: {}", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn rename_portable_dir(operation: &str, from: &Path, to: &Path) -> Result<(), EngineError> {
    rename_directory_with_retry(operation, from, to).map_err(|err| io_err(operation, err))
}

fn copy_dir_all(from: &Path, to: &Path) -> Result<(), EngineError> {
    fs::create_dir_all(to).map_err(|e| io_err("create dir", e))?;
    for entry in fs::read_dir(from).map_err(|e| io_err("read dir", e))? {
        let entry = entry.map_err(|e| io_err("read dir entry", e))?;
        let ty = entry.file_type().map_err(|e| io_err("read file type", e))?;
        let dest = to.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dest)?;
        } else if ty.is_file() {
            let source_len = entry
                .metadata()
                .map_err(|e| io_err("read source file metadata", e))?
                .len();
            let copied = fs::copy(entry.path(), &dest).map_err(|e| io_err("copy file", e))?;
            let destination_len = fs::metadata(&dest)
                .map_err(|e| io_err("read copied file metadata", e))?
                .len();
            if copied != source_len || destination_len != source_len {
                return Err(EngineError::Io(format!(
                    "portable payload copy was incomplete: {} -> {} (source={source_len}, copied={copied}, destination={destination_len})",
                    entry.path().display(),
                    dest.display()
                )));
            }
        } else {
            return Err(EngineError::Io(format!(
                "portable payload contains an unsupported filesystem entry: {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn restore_encoded_node_modules_path(path: &Path) -> PathBuf {
    let mut restored = PathBuf::new();
    let mut in_node_modules = false;
    for component in path.components() {
        let value = component.as_os_str().to_string_lossy();
        if value.eq_ignore_ascii_case("node_modules") {
            in_node_modules = true;
            restored.push(value.as_ref());
        } else if in_node_modules {
            restored.push(
                value
                    .replace("%40", "@")
                    .replace("%24", "$")
                    .replace("%2B", "+"),
            );
        } else {
            restored.push(value.as_ref());
        }
    }
    restored
}

fn extract_msix(msix_path: &Path, dest: &Path) -> Result<String, EngineError> {
    let file = fs::File::open(msix_path).map_err(|e| io_err("open MSIX", e))?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|e| EngineError::Msix(format!("open zip: {e}")))?;
    let mut manifest_xml = None;

    for idx in 0..zip.len() {
        let mut file = zip
            .by_index(idx)
            .map_err(|e| EngineError::Msix(format!("read zip entry {idx}: {e}")))?;
        let Some(enclosed) = file.enclosed_name() else {
            continue;
        };
        let out_path = dest.join(&enclosed);
        if file.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| io_err("create extracted dir", e))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("create extracted parent", e))?;
        }
        let mut out = create_extracted_file(&out_path)?;
        let expected_len = file.size();
        let extracted_len =
            std::io::copy(&mut file, &mut out).map_err(|e| io_err("extract file", e))?;
        if extracted_len != expected_len {
            return Err(EngineError::Msix(format!(
                "MSIX entry extraction was incomplete: {} (expected={expected_len}, actual={extracted_len})",
                enclosed.display()
            )));
        }

        if enclosed
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("AppxManifest.xml"))
            && enclosed.components().count() == 1
        {
            let mut xml = String::new();
            fs::File::open(&out_path)
                .and_then(|mut f| f.read_to_string(&mut xml))
                .map_err(|e| io_err("read extracted AppxManifest.xml", e))?;
            manifest_xml = Some(xml);
        }
    }

    manifest_xml.ok_or_else(|| EngineError::Msix("MSIX missing AppxManifest.xml".to_string()))
}

/// Entry-executable basenames the Codex lineage has shipped, newest first.
/// Post-merge packages keep a legacy `Codex.exe` next to the real entrypoint,
/// so `ChatGPT.exe` must win when the manifest can't tell us (it normally can).
const APP_EXE_CANDIDATES: [&str; 2] = ["ChatGPT.exe", "Codex.exe"];
const PORTABLE_SHELL_OWNERSHIP_SCHEMA: u32 = 1;
const PORTABLE_SHELL_OWNERSHIP_PRODUCT: &str = "codex-app-manager";
const PORTABLE_SHELL_OWNERSHIP_FILE: &str = "portable-shell-ownership.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortableShellOwnership {
    schema_version: u32,
    product: String,
    #[serde(default)]
    install_roots: Vec<String>,
    #[serde(default)]
    shortcut_paths: Vec<String>,
}

fn portable_shell_ownership_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|local| {
        PathBuf::from(local)
            .join("io.github.wangnov.codexappmanager")
            .join(PORTABLE_SHELL_OWNERSHIP_FILE)
    })
}

fn record_portable_shell_ownership(
    install_root: &Path,
    shortcut: &Path,
) -> Result<(), EngineError> {
    validate_cleanup_path(install_root)?;
    validate_cleanup_path(shortcut)?;
    let path = portable_shell_ownership_path()
        .ok_or_else(|| EngineError::Install("LOCALAPPDATA is unavailable".to_string()))?;
    let parent = path.parent().ok_or_else(|| {
        EngineError::Install("portable shell ownership has no parent".to_string())
    })?;
    validate_cleanup_path(parent)?;
    fs::create_dir_all(parent)
        .map_err(|error| io_err("create shell ownership directory", error))?;
    validate_cleanup_path(&path)?;

    let mut record = if path.is_file() {
        let bytes = fs::read(&path).map_err(|error| io_err("read shell ownership", error))?;
        if bytes.len() > 64 * 1024 {
            return Err(EngineError::Install(
                "portable shell ownership record is too large".to_string(),
            ));
        }
        serde_json::from_slice::<PortableShellOwnership>(&bytes).map_err(|error| {
            EngineError::Install(format!("invalid shell ownership record: {error}"))
        })?
    } else if path.exists() {
        return Err(EngineError::Install(
            "portable shell ownership record is not a regular file".to_string(),
        ));
    } else {
        PortableShellOwnership {
            schema_version: PORTABLE_SHELL_OWNERSHIP_SCHEMA,
            product: PORTABLE_SHELL_OWNERSHIP_PRODUCT.to_string(),
            install_roots: Vec::new(),
            shortcut_paths: Vec::new(),
        }
    };
    if record.schema_version != PORTABLE_SHELL_OWNERSHIP_SCHEMA
        || record.product != PORTABLE_SHELL_OWNERSHIP_PRODUCT
    {
        return Err(EngineError::Install(
            "portable shell ownership record identity does not match".to_string(),
        ));
    }
    let root = install_root.to_string_lossy().into_owned();
    if !record
        .install_roots
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&root))
    {
        record.install_roots.push(root);
    }
    let shortcut = shortcut.to_string_lossy().into_owned();
    if !record
        .shortcut_paths
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&shortcut))
    {
        record.shortcut_paths.push(shortcut);
    }
    record
        .install_roots
        .sort_by_key(|value| value.to_ascii_lowercase());
    record
        .shortcut_paths
        .sort_by_key(|value| value.to_ascii_lowercase());
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|error| EngineError::Install(format!("serialize shell ownership: {error}")))?;
    fs::write(path, bytes).map_err(|error| io_err("write shell ownership", error))
}

fn find_exe_named(root: &Path, name: &str) -> Result<Option<PathBuf>, EngineError> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| io_err("walk extracted MSIX", e))? {
            let entry = entry.map_err(|e| io_err("walk extracted MSIX entry", e))?;
            let path = entry.path();
            let ty = entry.file_type().map_err(|e| io_err("read file type", e))?;
            if ty.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
            {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

/// Locate the app's entry executable in an extracted MSIX.
///
/// The manifest's `Application@Executable` is authoritative: when declared it
/// is resolved as a package-root relative path, then by basename — and a
/// declared entry that cannot be found is a hard error, NOT a fallback case.
/// Falling back would silently select a non-entry binary (e.g. the legacy
/// `Codex.exe` shipped next to the real `ChatGPT.exe`) when the true entry is
/// missing or quarantined, and the install would then health-check the wrong
/// binary. The known-name candidates only serve manifests with no
/// `<Application>` declaration at all.
fn find_app_exe(root: &Path, manifest_xml: &str) -> Result<PathBuf, EngineError> {
    if let Some(declared) = crate::msix::parse_appx_application_executable(manifest_xml) {
        // Manifest paths use either separator; resolve component-wise. Only the
        // exact declared path counts — matching a same-named file elsewhere in
        // the package would select (and copy the parent directory of) a binary
        // that is not the entry.
        let relative: PathBuf = declared.replace('\\', "/").split('/').collect();
        let direct = root.join(&relative);
        if direct.is_file() {
            return Ok(direct);
        }
        return Err(EngineError::Msix(format!(
            "MSIX manifest declares entry executable '{declared}' but it is missing from the payload"
        )));
    }
    for name in APP_EXE_CANDIDATES {
        if let Some(found) = find_exe_named(root, name)? {
            return Ok(found);
        }
    }
    Err(EngineError::Msix(
        "MSIX did not contain an app entry executable (ChatGPT.exe / Codex.exe)".to_string(),
    ))
}

/// The entry executable of an installed portable root. Reads the payload's
/// `AppxManifest.xml` (written at install time) for the declared executable's
/// basename — the payload root is the exe's directory, so only the basename
/// applies. A declared-but-missing entry returns `None` (the install is
/// broken; picking a leftover non-entry binary would mask that). The known
/// entry names are probed only for roots without a declaring manifest.
pub fn installed_app_exe(install_root: &Path) -> Option<PathBuf> {
    let manifest = install_root.join("AppxManifest.xml");
    if let Ok(xml) = fs::read_to_string(&manifest) {
        if let Some(declared) = crate::msix::parse_appx_application_executable(&xml) {
            let basename = declared.replace('\\', "/");
            let name = basename.rsplit('/').next()?;
            let exe = install_root.join(name);
            return exe.is_file().then_some(exe);
        }
    }
    APP_EXE_CANDIDATES
        .into_iter()
        .map(|name| install_root.join(name))
        .find(|exe| exe.is_file())
}

/// Resolve the executable the manager is allowed to launch for a portable
/// install. USB payloads keep the official MSIX executable behind a shim at
/// the manifest-declared path; when that overlay exists, verify its fixed
/// filenames and recorded hashes before returning the preserved executable.
pub fn installed_codex_launch_exe(install_root: &Path) -> Result<PathBuf, EngineError> {
    installed_codex_launch_exe_with_usb_gate(install_root, false, false)
}

/// Resolve a USB Codex executable only when the direct-entry shim overlay is
/// present and its recorded hashes match. Older USB installs without the
/// overlay must be repaired before the manager can launch Codex.
pub fn installed_usb_codex_launch_exe(install_root: &Path) -> Result<PathBuf, EngineError> {
    installed_codex_launch_exe_with_usb_gate(install_root, true, true)
}

/// Resolve a portable entry from a validated USB context without making the
/// direct-entry overlay mandatory. Legacy schema 2 bundles use this path.
pub fn installed_codex_launch_exe_for_usb_mode(
    install_root: &Path,
) -> Result<PathBuf, EngineError> {
    installed_codex_launch_exe_with_usb_gate(install_root, false, true)
}

fn installed_codex_launch_exe_with_usb_gate(
    install_root: &Path,
    require_usb_overlay: bool,
    allow_usb_overlay: bool,
) -> Result<PathBuf, EngineError> {
    let entry = installed_app_exe(install_root).ok_or_else(|| {
        EngineError::Msix(format!(
            "portable install has no manifest-declared application entry under {}",
            install_root.display()
        ))
    })?;
    if !allow_usb_overlay {
        return Ok(entry);
    }
    let metadata_path = install_root.join(USB_ENTRY_OVERLAY_FILE);
    if !metadata_path.exists() {
        if require_usb_overlay {
            return Err(EngineError::Msix(
                "U 盘 Codex 尚未安装直接入口授权组件，请在管理器中修复或重新安装 Codex".to_string(),
            ));
        }
        return Ok(entry);
    }
    let metadata_bytes = fs::read(&metadata_path)
        .map_err(|error| io_err("read USB direct-entry overlay metadata", error))?;
    let metadata: UsbEntryOverlay = serde_json::from_slice(&metadata_bytes).map_err(|error| {
        EngineError::Msix(format!(
            "USB direct-entry overlay metadata is invalid: {error}"
        ))
    })?;
    let trusted_shim_path = install_root
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("CodexEntryShim.exe"))
        .filter(|path| path.is_file())
        .ok_or_else(|| {
            EngineError::Msix(
                "USB direct-entry overlay has no bundle-root CodexEntryShim.exe".to_string(),
            )
        })?;
    let trusted_shim_sha256 = crate::download::sha256_file(&trusted_shim_path)?;
    let declared = fs::read_to_string(install_root.join("AppxManifest.xml"))
        .map_err(|error| io_err("read USB AppxManifest.xml", error))?;
    let declared = crate::msix::parse_appx_application_executable(&declared)
        .and_then(|value| {
            value
                .replace('\\', "/")
                .rsplit('/')
                .next()
                .map(str::to_string)
        })
        .ok_or_else(|| EngineError::Msix("USB AppxManifest.xml entry is invalid".to_string()))?;
    if metadata.schema_version != USB_ENTRY_OVERLAY_SCHEMA
        || metadata.original_executable != USB_ENTRY_ORIGINAL_EXE
        || metadata.entry_executable != declared
        || !metadata
            .original_sha256
            .eq_ignore_ascii_case(&crate::download::sha256_file(
                &install_root.join(USB_ENTRY_ORIGINAL_EXE),
            )?)
        || !metadata
            .shim_sha256
            .eq_ignore_ascii_case(&crate::download::sha256_file(&entry)?)
        || !metadata
            .shim_sha256
            .eq_ignore_ascii_case(&trusted_shim_sha256)
    {
        return Err(EngineError::Msix(
            "USB direct-entry overlay changed or does not match its manifest".to_string(),
        ));
    }
    let alias_path = install_root.join("Codex.exe");
    if alias_path.is_file() && !same_entry_basename(&alias_path, &entry) {
        let alias = metadata
            .aliases
            .iter()
            .find(|alias| alias.executable.eq_ignore_ascii_case("Codex.exe"))
            .ok_or_else(|| {
                EngineError::Msix(
                    "USB direct-entry overlay does not protect the Codex.exe package alias"
                        .to_string(),
                )
            })?;
        if alias.original_executable != USB_ENTRY_ALIAS_ORIGINAL_EXE
            || !alias
                .original_sha256
                .eq_ignore_ascii_case(&crate::download::sha256_file(
                    &install_root.join(USB_ENTRY_ALIAS_ORIGINAL_EXE),
                )?)
            || !alias
                .shim_sha256
                .eq_ignore_ascii_case(&crate::download::sha256_file(&alias_path)?)
            || !alias.shim_sha256.eq_ignore_ascii_case(&trusted_shim_sha256)
        {
            return Err(EngineError::Msix(
                "USB Codex.exe alias overlay changed or does not match its manifest".to_string(),
            ));
        }
    }
    Ok(install_root.join(USB_ENTRY_ORIGINAL_EXE))
}

const USB_ENTRY_OVERLAY_SCHEMA: u32 = 2;
const USB_ENTRY_OVERLAY_FILE: &str = "codex-usb-entry-overlay.json";
const USB_ENTRY_ORIGINAL_EXE: &str = "CodexCore.dat";
const USB_ENTRY_ALIAS_ORIGINAL_EXE: &str = "CodexAliasCore.dat";
const USB_INTEGRITY_RECOVERY_SCHEMA: u32 = 1;
const USB_INTEGRITY_RECOVERY_JOURNAL: &str = "codex-usb-integrity-recovery.json";
const USB_INTEGRITY_CORE_BACKUP: &str = "CodexCore.dat.codex-usb-recovery.bak";
const USB_INTEGRITY_OVERLAY_BACKUP: &str = "codex-usb-entry-overlay.json.codex-usb-recovery.bak";

fn same_entry_basename(left: &Path, right: &Path) -> bool {
    left.file_name()
        .zip(right.file_name())
        .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsbEntryOverlay {
    schema_version: u32,
    entry_executable: String,
    original_executable: String,
    original_sha256: String,
    shim_sha256: String,
    aliases: Vec<UsbEntryAliasOverlay>,
}

/// Durable description of the only two PE/overlay states accepted during USB
/// startup recovery. The fixed backup filenames live beside this journal; the
/// journal never contains a drive letter or caller-controlled path.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UsbIntegrityRecoveryJournal {
    schema_version: u32,
    old_core_sha256: String,
    new_core_sha256: String,
    old_overlay_sha256: String,
    new_overlay_sha256: String,
    asar_header_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsbEntryAliasOverlay {
    executable: String,
    original_executable: String,
    original_sha256: String,
    shim_sha256: String,
}

fn install_usb_entry_overlay(
    payload: &Path,
    manifest_xml: &str,
    shim_path: &Path,
) -> Result<(), EngineError> {
    if !shim_path.is_file() {
        return Err(EngineError::Install(format!(
            "USB direct-entry shim is missing: {}",
            shim_path.display()
        )));
    }
    let declared = crate::msix::parse_appx_application_executable(manifest_xml)
        .and_then(|value| {
            value
                .replace('\\', "/")
                .rsplit('/')
                .next()
                .map(str::to_string)
        })
        .filter(|value| {
            value.eq_ignore_ascii_case("ChatGPT.exe") || value.eq_ignore_ascii_case("Codex.exe")
        })
        .ok_or_else(|| {
            EngineError::Msix(
                "USB MSIX manifest entry is not a supported Codex executable".to_string(),
            )
        })?;
    let declared_path = payload.join(&declared);
    if !declared_path.is_file() {
        return Err(EngineError::Msix(format!(
            "USB MSIX manifest entry is missing from extracted payload: {declared}"
        )));
    }
    let original_path = payload.join(USB_ENTRY_ORIGINAL_EXE);
    if original_path.exists() || payload.join(USB_ENTRY_OVERLAY_FILE).exists() {
        return Err(EngineError::Install(
            "USB direct-entry overlay destination already exists".to_string(),
        ));
    }
    let original_sha256 = crate::download::sha256_file(&declared_path)?;
    let shim_sha256 = crate::download::sha256_file(shim_path)?;
    fs::rename(&declared_path, &original_path)
        .map_err(|error| io_err("preserve official USB Codex executable", error))?;
    fs::copy(shim_path, &declared_path)
        .map_err(|error| io_err("install USB direct-entry shim", error))?;
    let alias_path = payload.join("Codex.exe");
    let mut aliases = Vec::new();
    if alias_path.is_file() && !same_entry_basename(&alias_path, &declared_path) {
        let alias_original_path = payload.join(USB_ENTRY_ALIAS_ORIGINAL_EXE);
        if alias_original_path.exists() {
            return Err(EngineError::Install(
                "USB Codex alias overlay destination already exists".to_string(),
            ));
        }
        let alias_original_sha256 = crate::download::sha256_file(&alias_path)?;
        fs::rename(&alias_path, &alias_original_path)
            .map_err(|error| io_err("preserve official USB Codex alias", error))?;
        fs::copy(shim_path, &alias_path)
            .map_err(|error| io_err("install USB Codex alias shim", error))?;
        aliases.push(UsbEntryAliasOverlay {
            executable: "Codex.exe".to_string(),
            original_executable: USB_ENTRY_ALIAS_ORIGINAL_EXE.to_string(),
            original_sha256: alias_original_sha256,
            shim_sha256: shim_sha256.clone(),
        });
    }
    let metadata = UsbEntryOverlay {
        schema_version: USB_ENTRY_OVERLAY_SCHEMA,
        entry_executable: declared,
        original_executable: USB_ENTRY_ORIGINAL_EXE.to_string(),
        original_sha256,
        shim_sha256,
        aliases,
    };
    let encoded = serde_json::to_vec_pretty(&metadata)
        .map_err(|error| EngineError::Install(format!("encode USB entry overlay: {error}")))?;
    fs::write(payload.join(USB_ENTRY_OVERLAY_FILE), encoded)
        .map_err(|error| io_err("write USB direct-entry overlay metadata", error))?;
    Ok(())
}

/// Finish assembling the journal's canonical payload before any live tree is moved.
/// Windows can deny a directory rename even when an open child allows deletion.
fn stage_usb_payload(source: &Path, ready: &Path) -> Result<(), EngineError> {
    match fs::rename(source, ready) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(err) if is_transient_windows_fs_error(&err) => {
            log::warn!("USB staging directory rename blocked: {err}; staging its entries separately");
            stage_blocked_usb_directory(source, ready)
        }
        Err(err) => Err(io_err("stage complete USB payload", err)),
    }
}

#[cfg(windows)]
fn stage_blocked_usb_directory(source: &Path, ready: &Path) -> Result<(), EngineError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

    // Both directories belong to this Extracting transaction. Never merge
    // with an existing destination or publish the partly transferred tree.
    fs::create_dir(ready)
        .map_err(|e| io_err(&format!("create USB staging directory {}", ready.display()), e))?;
    let entries = fs::read_dir(source)
        .and_then(|entries| entries.map(|entry| entry.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>())
        .map_err(|e| io_err(&format!("list USB staging directory {}", source.display()), e))?;
    for name in entries {
        let from = source.join(&name);
        let to = ready.join(name);
        let failure = |err| io_err(&format!("stage USB entry {}", from.display()), err);
        let meta = fs::symlink_metadata(&from).map_err(failure)?;
        if has_windows_reparse_attribute(meta.file_attributes()) || !(meta.is_dir() || meta.is_file()) {
            // Move the entry itself. Never follow a link to copy its contents.
            fs::rename(&from, &to).map_err(failure)?;
        } else if meta.is_dir() {
            match fs::rename(&from, &to) {
                Ok(()) => (),
                Err(e) if is_transient_windows_fs_error(&e) => {
                    stage_blocked_usb_directory(&from, &to)?;
                }
                Err(e) => return Err(failure(e)),
            }
        } else {
            // A delete-sharing reader permits a file rename, but its open
            // handle would follow the file and block the final directory swap.
            // Hold this read handle through the move to exclude such readers.
            let moved = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_DELETE)
                .open(&from)
                .and_then(|_held| fs::rename(&from, &to));
            match moved {
                Ok(()) => (),
                Err(e) if is_transient_windows_fs_error(&e) => {
                    log::info!("copying blocked USB staging file {}", from.display());
                    filesystem_operation_with_retry(
                        "copy blocked USB staging file", &from, Some(&to),
                        || {
                            let _stable_source = fs::OpenOptions::new()
                                .read(true)
                                .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
                                .open(&from)?;
                            fs::copy(&from, &to).map(|_| ())
                        },
                        std::thread::sleep,
                    ).map_err(failure)?;
                }
                Err(e) => return Err(failure(e)),
            }
        }
    }
    Ok(())
}

fn prepare_portable_payload(
    msix_path: &Path,
    work_dir: &Path,
    runtime_root: &Path,
    usb_entry_shim: Option<&Path>,
    progress: Option<&PortableExtractionProgressObserver<'_>>,
) -> Result<PreparedPortable, EngineError> {
    let extracted = work_dir.join("extracted");
    let ready = work_dir.join("payload");
    let payload = if usb_entry_shim.is_some() { work_dir.join("assembling") } else { ready.clone() };
    if extracted.exists() {
        fs::remove_dir_all(&extracted).map_err(|e| io_err("clear extracted dir", e))?;
    }
    if payload.exists() {
        fs::remove_dir_all(&payload).map_err(|e| io_err("clear payload dir", e))?;
    }
    fs::create_dir_all(&payload).map_err(|e| io_err("create payload dir", e))?;

    // The previous implementation unpacked the complete MSIX to
    // `work_dir/extracted` and then copied the executable directory to
    // `work_dir/payload`. For the real Codex package that meant roughly 1.96
    // GB of app files were written to a removable drive twice, with no
    // observable progress between the two writes. Prefer the manifest's
    // authoritative executable path and stream only its containing tree
    // directly into the transactional payload. This keeps the old full
    // extraction path as a compatibility fallback for malformed/minimal
    // manifests that do not declare an Application executable.
    let package_file = fs::File::open(msix_path).map_err(|e| io_err("open MSIX", e))?;
    let mut package = zip::ZipArchive::new(package_file)
        .map_err(|e| EngineError::Msix(format!("open zip: {e}")))?;
    let mut manifest_entry = package
        .by_name("AppxManifest.xml")
        .map_err(|e| EngineError::Msix(format!("read AppxManifest.xml: {e}")))?;
    let mut manifest_xml = String::new();
    manifest_entry
        .read_to_string(&mut manifest_xml)
        .map_err(|e| io_err("decode AppxManifest.xml", e))?;
    drop(manifest_entry);

    let identity = parse_appx_manifest_xml(&manifest_xml)?;
    let mut selected_bytes = 0u64;
    let mut extracted_files = 0usize;
    let mut extracted_bytes = 0u64;
    if let Some(declared) = crate::msix::parse_appx_application_executable(&manifest_xml) {
        let declared_relative: PathBuf = declared.replace('\\', "/").split('/').collect();
        let app_prefix = declared_relative.parent().unwrap_or_else(|| Path::new(""));

        let mut selected_entries = 0usize;
        for idx in 0..package.len() {
            let entry = package
                .by_index(idx)
                .map_err(|e| EngineError::Msix(format!("read zip entry {idx}: {e}")))?;
            let Some(enclosed) = entry.enclosed_name() else {
                continue;
            };
            if enclosed.starts_with(app_prefix) {
                selected_entries += 1;
                if !entry.is_dir() {
                    selected_bytes = selected_bytes.saturating_add(entry.size());
                }
            }
        }
        log::info!(
            "portable extraction started route=declared-app package={} destination={} entries={} bytes={} declared_executable={}",
            msix_path.display(),
            payload.display(),
            selected_entries,
            selected_bytes,
            declared
        );

        if let Some(observer) = progress {
            observer(PortableExtractionProgress {
                stage: PortableInstallStage::Extracting,
                completed_bytes: 0,
                total_bytes: selected_bytes,
                files_completed: 0,
            })?;
        }

        let mut last_logged_bytes = 0u64;
        let mut last_logged_files = 0usize;
        let mut last_reported_bytes = 0u64;
        let mut last_reported_at = Instant::now();
        let mut copy_buffer = vec![0u8; EXTRACTION_COPY_BUFFER_BYTES];
        let mut declared_entry_found = false;
        for idx in 0..package.len() {
            let mut entry = package
                .by_index(idx)
                .map_err(|e| EngineError::Msix(format!("read zip entry {idx}: {e}")))?;
            let Some(enclosed) = entry.enclosed_name() else {
                continue;
            };
            if !enclosed.starts_with(app_prefix) {
                continue;
            }
            if enclosed == declared_relative {
                declared_entry_found = true;
            }
            let relative = enclosed.strip_prefix(app_prefix).map_err(|_| {
                EngineError::Msix("MSIX app entry path was not under its app directory".to_string())
            })?;
            let relative = restore_encoded_node_modules_path(relative);
            let output = payload.join(&relative);
            if entry.is_dir() {
                fs::create_dir_all(&output).map_err(|e| io_err("create extracted dir", e))?;
                continue;
            }
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent).map_err(|e| io_err("create extracted parent", e))?;
            }
            let expected_len = entry.size();
            let mut out = create_extracted_file(&output)?;
            // `std::io::copy` uses a small internal buffer.  A reusable 1 MiB
            // buffer reduces syscall overhead on a USB target while allowing
            // us to publish progress during large individual files instead of
            // waiting for the next file boundary.
            let mut extracted_len = 0u64;
            loop {
                let read = entry
                    .read(&mut copy_buffer)
                    .map_err(|e| io_err("extract app file", e))?;
                if read == 0 {
                    break;
                }
                out.write_all(&copy_buffer[..read])
                    .map_err(|e| io_err("write extracted app file", e))?;
                extracted_len = extracted_len.saturating_add(read as u64);
                extracted_bytes = extracted_bytes.saturating_add(read as u64);
                if let Some(observer) = progress {
                    if extracted_bytes.saturating_sub(last_reported_bytes)
                        >= EXTRACTION_PROGRESS_BYTES
                        || last_reported_at.elapsed() >= EXTRACTION_PROGRESS_INTERVAL
                    {
                        observer(PortableExtractionProgress {
                            stage: PortableInstallStage::Extracting,
                            completed_bytes: extracted_bytes,
                            total_bytes: selected_bytes,
                            files_completed: extracted_files as u64,
                        })?;
                        last_reported_bytes = extracted_bytes;
                        last_reported_at = Instant::now();
                    }
                }
            }
            out.flush()
                .map_err(|e| io_err("flush extracted app file", e))?;
            if extracted_len != expected_len {
                return Err(EngineError::Msix(format!(
                    "MSIX app entry extraction was incomplete: {} (expected={expected_len}, actual={extracted_len})",
                    enclosed.display()
                )));
            }
            // While the extraction writer is open, Windows cannot grant another
            // handle that denies writes. Apply the existing USB sidecar edit
            // here; the later compatibility pass can inspect it read-only.
            if usb_entry_shim.is_some()
                && relative.strip_prefix("resources").is_ok_and(|sidecar| {
                    CODEX_CONSOLE_SUBSYSTEM_EXECUTABLES.iter().any(|name| sidecar == Path::new(name))
                })
            {
                patch_console_subsystem_executable(&output)?;
            }
            drop(out);
            let destination_len = fs::metadata(&output)
                .map_err(|e| io_err("read extracted app file metadata", e))?
                .len();
            if destination_len != expected_len {
                return Err(EngineError::Msix(format!(
                    "MSIX app entry was written incompletely: {} (expected={expected_len}, actual={destination_len})",
                    enclosed.display()
                )));
            }
            extracted_files += 1;
            if let Some(observer) = progress {
                observer(PortableExtractionProgress {
                    stage: PortableInstallStage::Extracting,
                    completed_bytes: extracted_bytes,
                    total_bytes: selected_bytes,
                    files_completed: extracted_files as u64,
                })?;
                last_reported_bytes = extracted_bytes;
                last_reported_at = Instant::now();
            }
            if extracted_bytes.saturating_sub(last_logged_bytes) >= 128 * 1024 * 1024
                || extracted_files.saturating_sub(last_logged_files) >= 512
            {
                log::info!(
                    "portable extraction progress route=declared-app destination={} files={} bytes={} total_bytes={}",
                    payload.display(),
                    extracted_files,
                    extracted_bytes,
                    selected_bytes
                );
                last_logged_bytes = extracted_bytes;
                last_logged_files = extracted_files;
            }
        }
        if !declared_entry_found {
            return Err(EngineError::Msix(format!(
                "MSIX manifest declares entry executable '{declared}' but it is missing from the payload"
            )));
        }
        if let Some(observer) = progress {
            observer(PortableExtractionProgress {
                stage: PortableInstallStage::Extracting,
                completed_bytes: extracted_bytes,
                total_bytes: selected_bytes,
                files_completed: extracted_files as u64,
            })?;
        }
        log::info!(
            "portable extraction completed route=declared-app destination={} files={} bytes={}",
            payload.display(),
            extracted_files,
            extracted_bytes
        );
    } else {
        log::info!(
            "portable extraction started route=full-package-fallback package={} destination={}",
            msix_path.display(),
            payload.display()
        );
        fs::create_dir_all(&extracted).map_err(|e| io_err("create extracted dir", e))?;
        let extracted_manifest = extract_msix(msix_path, &extracted)?;
        let exe = find_app_exe(&extracted, &extracted_manifest)?;
        let exe_dir = exe.parent().ok_or_else(|| {
            EngineError::Msix("app entry executable had no parent directory".to_string())
        })?;
        copy_dir_all(exe_dir, &payload)?;
        log::info!(
            "portable extraction completed route=full-package-fallback destination={}",
            payload.display()
        );
    }

    fs::write(payload.join("AppxManifest.xml"), &manifest_xml)
        .map_err(|e| io_err("write portable AppxManifest.xml", e))?;

    if let Some(shim_path) = usb_entry_shim {
        install_usb_entry_overlay(&payload, &manifest_xml, shim_path)?;
    }

    if let Some(observer) = progress {
        observer(PortableExtractionProgress {
            stage: PortableInstallStage::StartupCompatibility,
            completed_bytes: extracted_bytes,
            total_bytes: selected_bytes,
            files_completed: extracted_files as u64,
        })?;
    }

    // Apply the unpackaged-launch compatibility fix before the transactional
    // payload is moved into place.  The operation is idempotent and is also
    // repeated lazily at launch so an already-installed tree upgraded by an
    // older manager is repaired without requiring a second reinstall.
    if let Err(error) = ensure_portable_codex_startup_compatibility_with_runtime_root(
        &payload,
        runtime_root,
        None,
        usb_entry_shim.is_some(),
        true,
    ) {
        // A USB install must not commit until its required runtime patches and
        // existing integrity update have completed. Retry can reuse the old
        // installation; a later launch is not evidence of successful setup.
        if usb_entry_shim.is_some() {
            return Err(error);
        }
        // Preserve the ordinary (non-USB) portable behavior for a transient
        // indexer/Defender lock. Its launch retries startup compatibility.
        log::warn!(
            "portable Codex startup compatibility patch deferred path={} error={error}",
            payload.display()
        );
    }

    if usb_entry_shim.is_some() {
        stage_usb_payload(&payload, &ready)?;
    }
    Ok(PreparedPortable {
        payload_dir: ready,
        identity,
    })
}

#[cfg(any(windows, test))]
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(windows)]
fn powershell_exe() -> PathBuf {
    std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .map(|windir| {
            windir
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

#[cfg(windows)]
fn run_powershell(script: &str) -> Result<String, EngineError> {
    // Shortcut/uninstall metadata scripts can wait on COM or registry work; use
    // the install budget so a stuck policy machine cannot hang forever.
    run_powershell_with_limits(script, RunLimits::install())
}

#[cfg(windows)]
fn run_powershell_with_limits(script: &str, limits: RunLimits) -> Result<String, EngineError> {
    let mut command = hidden_command(powershell_exe());
    command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    let output = run_capturing(command, limits, None)
        .map_err(|e| EngineError::Install(format!("powershell: {}", e.message())))?;
    if !output.status.success() {
        return Err(EngineError::Install(format!(
            "powershell failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn close_codex_gracefully_for_root(timeout_secs: u64, root: &Path) -> Result<(), EngineError> {
    crate::windows_process::close_codex_processes_for_root(timeout_secs, root)
}

/// Whether Codex currently has any process running from this exact install
/// root. The same native, path-pinned discovery is used by the close gate.
pub fn codex_running_for_root(root: &Path) -> Result<bool, EngineError> {
    crate::windows_process::codex_processes_running_for_root(root)
}

#[cfg(windows)]
fn create_start_menu_shortcut_script(install_root: &Path, shortcut: &Path, exe: &Path) -> String {
    format!(
        r#"
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut({shortcut})
$shortcut.TargetPath = {target}
$shortcut.WorkingDirectory = {workdir}
$shortcut.IconLocation = {icon}
$shortcut.Description = 'codex-app-manager:managed-portable'
$shortcut.Save()
$acl = Get-Acl -LiteralPath {shortcut}
$accounts = New-Object System.Collections.Generic.List[string]
try {{
  $accounts.Add(([Security.Principal.WindowsIdentity]::GetCurrent().User.Translate([Security.Principal.NTAccount]).Value))
}} catch {{ }}
if ($env:USERDOMAIN -and $env:USERNAME) {{
  try {{
    $accounts.Add((New-Object -TypeName System.Security.Principal.NTAccount -ArgumentList @($env:USERDOMAIN, $env:USERNAME)).Value)
  }} catch {{ }}
}}
if ($accounts.Count -eq 0) {{ throw '无法确定快捷方式所属用户' }}
foreach ($account in @($accounts | Select-Object -Unique)) {{
  $rule = New-Object System.Security.AccessControl.FileSystemAccessRule($account, 'FullControl', 'Allow')
  $acl.SetAccessRule($rule)
}}
Set-Acl -LiteralPath {shortcut} -AclObject $acl
"#,
        shortcut = ps_quote(&shortcut.to_string_lossy()),
        target = ps_quote(&exe.to_string_lossy()),
        workdir = ps_quote(&install_root.to_string_lossy()),
        icon = ps_quote(&format!("{},0", exe.to_string_lossy()))
    )
}

#[cfg(all(windows, not(test)))]
fn create_start_menu_shortcut(install_root: &Path) -> Result<bool, EngineError> {
    let Some(exe) = installed_app_exe(install_root) else {
        return Ok(false);
    };
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return Ok(false);
    };
    let shortcut = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Codex.lnk");
    let script = create_start_menu_shortcut_script(install_root, &shortcut, &exe);
    record_portable_shell_ownership(install_root, &shortcut)?;
    run_powershell(&script)?;
    Ok(true)
}

#[cfg(any(not(windows), test))]
fn create_start_menu_shortcut(_install_root: &Path) -> Result<bool, EngineError> {
    Ok(false)
}

#[cfg(windows)]
fn portable_uninstall_script(install_root: &Path) -> String {
    format!(
        r#"$root = '{root}'; $rootFull = ([IO.Path]::GetFullPath($root)).TrimEnd('\') + '\'; $locations = @(); if ($env:APPDATA) {{ $locations += (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'); $locations += (Join-Path $env:APPDATA 'Microsoft\Windows\Desktop') }}; if ($env:USERPROFILE) {{ $locations += (Join-Path $env:USERPROFILE 'Desktop') }}; if ($env:ProgramData) {{ $locations += (Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs'); $locations += (Join-Path $env:ProgramData 'Microsoft\Windows\Desktop') }}; if ($env:PUBLIC) {{ $locations += (Join-Path $env:PUBLIC 'Desktop') }}; $names = @('Codex.lnk','ChatGPT.lnk','CCSwitch.lnk','Codex Switch.lnk','OpenAI Codex.lnk'); foreach ($location in $locations) {{ foreach ($name in $names) {{ $shortcutPath = Join-Path $location $name; if (Test-Path -LiteralPath $shortcutPath -PathType Leaf) {{ try {{ $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcutPath); $target = [IO.Path]::GetFullPath([string]$link.TargetPath); if ($target.StartsWith($rootFull, [StringComparison]::OrdinalIgnoreCase)) {{ Remove-Item -LiteralPath $shortcutPath -Force -ErrorAction SilentlyContinue }} }} catch {{ }} }} }} }}; if ($env:LOCALAPPDATA) {{ Remove-Item -LiteralPath (Join-Path $env:LOCALAPPDATA 'io.github.wangnov.codexappmanager\portable-shell-ownership.json') -Force -ErrorAction SilentlyContinue }}; Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue; Remove-Item -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex' -Recurse -Force -ErrorAction SilentlyContinue"#,
        root = install_root.to_string_lossy().replace('\'', "''")
    )
}

#[cfg(all(windows, not(test)))]
fn register_uninstall_entry(
    install_root: &Path,
    version: &str,
    estimated_size_kb: u64,
) -> Result<bool, EngineError> {
    // Icon only — the entry works without one, so fall back to the legacy name.
    let exe = installed_app_exe(install_root).unwrap_or_else(|| install_root.join("Codex.exe"));
    let uninstall_script = portable_uninstall_script(install_root);
    // Wrap the script in DOUBLE quotes, not single, so Windows' uninstall entry
    // actually RUNS it: `-Command '<script>'` makes PowerShell evaluate the text
    // as one string literal and echo it back; `-Command "<script>"` executes it.
    // The install path sits in single quotes inside, and Windows paths can't
    // contain '"', so the outer double quotes stay unambiguous. -ExecutionPolicy
    // Bypass keeps a restrictive machine policy from blocking the removal.
    let uninstall_string = format!(
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"{uninstall_script}\""
    );
    let script = format!(
        r#"
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex'
New-Item -Path $key -Force | Out-Null
New-ItemProperty -Path $key -Name DisplayName -Value 'Codex' -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name DisplayVersion -Value {version} -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name Publisher -Value 'OpenAI' -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name CodexAppManagerProduct -Value 'codex-app-manager' -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name InstallLocation -Value {install_root} -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name DisplayIcon -Value {icon} -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name UninstallString -Value {uninstall_string} -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name QuietUninstallString -Value {uninstall_string} -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name NoModify -Value 1 -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $key -Name NoRepair -Value 1 -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $key -Name EstimatedSize -Value {estimated_size_kb} -PropertyType DWord -Force | Out-Null
"#,
        version = ps_quote(version),
        install_root = ps_quote(&install_root.to_string_lossy()),
        icon = ps_quote(&format!("{},0", exe.to_string_lossy())),
        uninstall_string = ps_quote(&uninstall_string),
        estimated_size_kb = estimated_size_kb.min(u32::MAX as u64)
    );
    run_powershell(&script)?;
    Ok(true)
}

#[cfg(any(not(windows), test))]
fn register_uninstall_entry(
    _install_root: &Path,
    _version: &str,
    _estimated_size_kb: u64,
) -> Result<bool, EngineError> {
    Ok(false)
}

#[cfg(any(windows, test))]
fn portable_metadata_ownership_script() -> &'static str {
    r#"
$ErrorActionPreference = 'Stop'
function Get-OwnedPortableEntry {
  $key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex'
  try { $entry = Get-ItemProperty -LiteralPath $key -ErrorAction Stop }
  catch { if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { return $null }; throw }
  $root = [string]$entry.InstallLocation
  if ([string]::IsNullOrWhiteSpace($root) -or -not [IO.Path]::IsPathRooted($root)) { return $null }
  if ($entry.CodexAppManagerProduct -eq 'codex-app-manager') { return $entry }
  # Legacy releases did not write an ownership marker. Only the exact old
  # command template, name and publisher prove that this manager created it.
  $template = @'
if ($env:APPDATA) { $Shortcut = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Codex.lnk'; Remove-Item -LiteralPath $Shortcut -Force -ErrorAction SilentlyContinue }; Remove-Item -LiteralPath '__ROOT__' -Recurse -Force -ErrorAction SilentlyContinue; Remove-Item -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex' -Recurse -Force -ErrorAction SilentlyContinue
'@
  $expected = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "' + $template.Trim().Replace('__ROOT__', $root.Replace("'", "''")) + '"'
  if ($entry.DisplayName -eq 'Codex' -and $entry.Publisher -eq 'OpenAI' -and [string]$entry.UninstallString -ceq $expected) { return $entry }
  return $null
}
function Get-PortableShellOwnership {
  if (-not $env:LOCALAPPDATA) { return $null }
  $path = Join-Path $env:LOCALAPPDATA 'io.github.wangnov.codexappmanager\portable-shell-ownership.json'
  if (-not (Test-Path -LiteralPath $path -PathType Leaf -ErrorAction Stop)) { return $null }
  try {
    $record = Get-Content -LiteralPath $path -Raw -Encoding UTF8 -ErrorAction Stop | ConvertFrom-Json
    if ([int]$record.schemaVersion -eq 1 -and [string]$record.product -eq 'codex-app-manager') { return $record }
  } catch { }
  return $null
}
function Get-PortableShellLocations {
  $locations = New-Object System.Collections.Generic.List[string]
  if ($env:APPDATA) {
    $locations.Add((Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'))
    $locations.Add((Join-Path $env:APPDATA 'Microsoft\Windows\Desktop'))
  }
  if ($env:USERPROFILE) { $locations.Add((Join-Path $env:USERPROFILE 'Desktop')) }
  if ($env:ProgramData) {
    $locations.Add((Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs'))
    $locations.Add((Join-Path $env:ProgramData 'Microsoft\Windows\Desktop'))
  }
  if ($env:PUBLIC) { $locations.Add((Join-Path $env:PUBLIC 'Desktop')) }
  return @($locations | Select-Object -Unique)
}
function Normalize-PortablePath([string]$value) {
  if ([string]::IsNullOrWhiteSpace($value)) { return $null }
  try { return [IO.Path]::GetFullPath($value).TrimEnd('\') } catch { return $null }
}
function Test-PortablePathUnderRoot([string]$child, [string]$root) {
  $childFull = Normalize-PortablePath $child
  $rootFull = Normalize-PortablePath $root
  if (-not $childFull -or -not $rootFull) { return $false }
  return $childFull.StartsWith(($rootFull + '\'), [StringComparison]::OrdinalIgnoreCase) -or
    $childFull.Equals($rootFull, [StringComparison]::OrdinalIgnoreCase)
}
function Get-PortableShortcutCandidates {
  $locations = @(Get-PortableShellLocations)
  $names = @('Codex.lnk','ChatGPT.lnk','CCSwitch.lnk','Codex Switch.lnk','OpenAI Codex.lnk')
  $candidates = New-Object System.Collections.Generic.List[string]
  foreach ($location in $locations) {
    foreach ($name in $names) {
      $candidates.Add((Join-Path $location $name))
    }
  }
  $record = Get-PortableShellOwnership
  if ($record) {
    foreach ($path in @($record.shortcutPaths)) {
      try {
        if ([IO.Path]::GetExtension([string]$path) -ieq '.lnk' -and
            (@($locations | Where-Object { Test-PortablePathUnderRoot ([string]$path) $_ }).Count -gt 0)) {
          $candidates.Add([string]$path)
        }
      } catch { }
    }
  }
  return @($candidates | Select-Object -Unique)
}
function Test-PortableShortcutOwned($shortcutPath, $entry, $record) {
  $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcutPath)
  if ([string]$link.Description -eq 'codex-app-manager:managed-portable') { return $true }
  $roots = New-Object System.Collections.Generic.List[string]
  if ($entry) { $roots.Add([string]$entry.InstallLocation) }
  if ($record) {
    foreach ($root in @($record.installRoots)) { $roots.Add([string]$root) }
  }
  foreach ($root in $roots) {
    if (Test-PortablePathUnderRoot ([string]$link.TargetPath) $root) { return $true }
  }
  return $false
}
"#
}

// Deliberately stricter than uninstall ownership: a user-created shortcut into
// a managed tree is not permission to redirect it to a different USB bundle.
#[cfg(any(windows, test))]
fn usb_shortcut_repair_policy_script() -> &'static str {
    r#"
function Test-OwnedUsbShortcutForRepair($shortcutPath, $link, $record) {
  if (-not [string]::IsNullOrWhiteSpace([string]$link.Arguments)) { return $false }
  $target = Normalize-PortablePath ([string]$link.TargetPath)
  if (-not $target -or $target -notmatch '\\apps\\Codex\\(CodexCore\.dat|ChatGPT\.exe|Codex\.exe)$') { return $false }
  if ([string]$link.Description -eq 'codex-app-manager:managed-portable') { return $true }
  if (-not $record) { return $false }
  $path = Normalize-PortablePath $shortcutPath
  $recordedPath = @($record.shortcutPaths | Where-Object { (Normalize-PortablePath ([string]$_)) -ieq $path }).Count -gt 0
  if (-not $recordedPath) { return $false }
  return @($record.installRoots | Where-Object { Test-PortablePathUnderRoot $target ([string]$_) }).Count -gt 0
}
"#
}

#[cfg(any(windows, test))]
fn repair_owned_usb_shortcuts_script(install_root: &Path, shim: &Path) -> String {
    format!(
        r#"{ownership}
{policy}
$record = Get-PortableShellOwnership
$repaired = $false
foreach ($shortcutPath in @(Get-PortableShortcutCandidates)) {{
  if (-not (Test-Path -LiteralPath $shortcutPath -PathType Leaf)) {{ continue }}
  $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcutPath)
  if (-not (Test-OwnedUsbShortcutForRepair $shortcutPath $link $record)) {{ continue }}
  $target = Normalize-PortablePath ([string]$link.TargetPath)
  # Keep live entries for other bundles. Also repair this bundle's old direct
  # Core.dat link, which bypasses the entry shim even though its file exists.
  if ((Test-Path -LiteralPath $target -PathType Leaf) -and $target -ine {core}) {{ continue }}
  $link.TargetPath = {shim}
  $link.WorkingDirectory = {workdir}
  $link.IconLocation = {shim}
  $link.Description = 'codex-app-manager:managed-portable'
  $link.Save()
  $repaired = $true
}}
if ($repaired) {{ 'repaired' }} else {{ 'unchanged' }}
"#,
        ownership = portable_metadata_ownership_script(),
        policy = usb_shortcut_repair_policy_script(),
        core = ps_quote(&install_root.join(USB_ENTRY_ORIGINAL_EXE).to_string_lossy()),
        shim = ps_quote(&shim.to_string_lossy()),
        workdir = ps_quote(&install_root.to_string_lossy()),
    )
}

/// Repair existing, positively owned USB shortcuts after bundle authorization.
/// Unknown provenance is intentionally left untouched; never create or delete
/// a shell entry, and never point one at the manager-only Core.dat payload.
#[cfg(all(windows, not(test)))]
pub fn repair_owned_usb_shortcuts(install_root: &Path) -> Result<bool, EngineError> {
    // This validates the existing overlay, including the bundle's trusted shim.
    // Its return value is the private payload, NOT the shortcut destination.
    installed_usb_codex_launch_exe(install_root)?;
    let shim = installed_app_exe(install_root)
        .ok_or_else(|| EngineError::Msix("USB shim entry is missing".to_string()))?;
    let output = run_powershell(&repair_owned_usb_shortcuts_script(install_root, &shim))?;
    let repaired = output.trim() == "repaired";
    if repaired {
        refresh_portable_shell_directories();
    }
    Ok(repaired)
}

#[cfg(any(not(windows), test))]
pub fn repair_owned_usb_shortcuts(_install_root: &Path) -> Result<bool, EngineError> {
    Ok(false)
}

#[cfg(windows)]
fn portable_stale_shortcut_script() -> String {
    format!(
        r#"{}
$entry = Get-OwnedPortableEntry
$record = Get-PortableShellOwnership
$removed = $false
$preserved = $false
foreach ($shortcutPath in @(Get-PortableShortcutCandidates)) {{
  if (-not (Test-Path -LiteralPath $shortcutPath -PathType Leaf -ErrorAction Stop)) {{ continue }}
  try {{
    $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcutPath)
    $target = [string]$link.TargetPath
    if (-not [string]::IsNullOrWhiteSpace($target) -and
        (Test-Path -LiteralPath $target -PathType Leaf -ErrorAction SilentlyContinue)) {{ continue }}
    if (-not (Test-PortableShortcutOwned $shortcutPath $entry $record)) {{ continue }}
    $deleted = $false
    for ($attempt = 0; $attempt -lt 8; $attempt++) {{
      try {{
        Remove-Item -LiteralPath $shortcutPath -Force -ErrorAction Stop
        if (-not (Test-Path -LiteralPath $shortcutPath -ErrorAction Stop)) {{
          $deleted = $true
          break
        }}
      }} catch {{
        if ($attempt -eq 7) {{ throw }}
      }}
      Start-Sleep -Milliseconds 125
    }}
    if (-not $deleted) {{ throw ('stale shortcut still present: ' + $shortcutPath) }}
    $removed = $true
  }} catch {{
    # A startup sweep is best-effort; uninstall remains the authoritative
    # cleanup path and reports permission/ownership failures to the user.
    $preserved = $true
  }}
}}
if ($removed) {{ 'removed' }} elseif ($preserved) {{ 'preserved' }} else {{ 'absent' }}
"#,
        portable_metadata_ownership_script(),
    )
}

fn metadata_cleanup_result(
    output: &str,
    label: &str,
) -> Result<(bool, Option<String>), EngineError> {
    match output.trim() {
        "removed" => Ok((true, None)),
        "absent" => Ok((false, None)),
        "preserved" => Ok((
            false,
            Some(format!(
                "Preserved unrelated/unverified {label}; no manager ownership proof."
            )),
        )),
        other => Err(EngineError::Install(format!(
            "{label} cleanup postcondition unknown: {other}"
        ))),
    }
}

#[cfg(all(windows, not(test)))]
fn portable_shell_search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let appdata = PathBuf::from(appdata);
        roots.push(
            appdata
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
        roots.push(appdata.join("Microsoft").join("Windows").join("Desktop"));
    }
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        roots.push(PathBuf::from(user_profile).join("Desktop"));
    }
    if let Some(program_data) = std::env::var_os("ProgramData") {
        let program_data = PathBuf::from(program_data);
        roots.push(
            program_data
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
        roots.push(
            program_data
                .join("Microsoft")
                .join("Windows")
                .join("Desktop"),
        );
    }
    if let Some(public) = std::env::var_os("PUBLIC") {
        roots.push(PathBuf::from(public).join("Desktop"));
    }
    roots.sort();
    roots.dedup();
    roots
}

#[cfg(all(windows, not(test)))]
fn refresh_portable_shell_directories() {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_UPDATEDIR, SHCNF_PATHW};

    for root in portable_shell_search_roots() {
        let wide = root
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        unsafe {
            SHChangeNotify(
                SHCNE_UPDATEDIR,
                SHCNF_PATHW,
                Some(wide.as_ptr() as *const std::ffi::c_void),
                None,
            );
        }
    }
}

#[cfg(all(windows, not(test)))]
pub fn cleanup_stale_portable_shortcuts() -> Result<bool, EngineError> {
    for root in portable_shell_search_roots() {
        validate_cleanup_path(&root)?;
    }
    let (removed, note) = metadata_cleanup_result(
        &run_powershell(&portable_stale_shortcut_script())?,
        "stale shell",
    )?;
    if let Some(note) = note {
        log::debug!("{note}");
    }
    if removed {
        refresh_portable_shell_directories();
    }
    Ok(removed)
}

#[cfg(any(not(windows), test))]
pub fn cleanup_stale_portable_shortcuts() -> Result<bool, EngineError> {
    Ok(false)
}

#[cfg(all(windows, not(test)))]
fn remove_start_menu_shortcut() -> Result<(bool, Option<String>), EngineError> {
    for root in portable_shell_search_roots() {
        validate_cleanup_path(&root)?;
    }
    let script = format!(
        r#"{}
$entry = Get-OwnedPortableEntry
$record = Get-PortableShellOwnership
$removed = $false
$preserved = $false
foreach ($shortcutPath in @(Get-PortableShortcutCandidates)) {{
  if (-not (Test-Path -LiteralPath $shortcutPath -PathType Leaf -ErrorAction Stop)) {{ continue }}
  $owned = $false
  try {{ $owned = Test-PortableShortcutOwned $shortcutPath $entry $record }} catch {{ $preserved = $true; continue }}
  if (-not $owned) {{ $preserved = $true; continue }}
  $deleted = $false
  for ($attempt = 0; $attempt -lt 8; $attempt++) {{
    try {{
      Remove-Item -LiteralPath $shortcutPath -Force -ErrorAction Stop
      if (-not (Test-Path -LiteralPath $shortcutPath -ErrorAction Stop)) {{
        $deleted = $true
        break
      }}
    }} catch {{
      if ($attempt -eq 7) {{ throw }}
    }}
    Start-Sleep -Milliseconds 125
  }}
  if (-not $deleted) {{ throw ('shortcut still present: ' + $shortcutPath) }}
  $removed = $true
}}
$ownershipPath = if ($env:LOCALAPPDATA) {{ Join-Path $env:LOCALAPPDATA 'io.github.wangnov.codexappmanager\portable-shell-ownership.json' }} else {{ $null }}
if ($ownershipPath -and (Test-Path -LiteralPath $ownershipPath -PathType Leaf -ErrorAction Stop) -and -not $preserved) {{
  Remove-Item -LiteralPath $ownershipPath -Force -ErrorAction Stop
}}
if ($removed) {{ 'removed' }} elseif ($preserved) {{ 'preserved' }} else {{ 'absent' }}
"#,
        portable_metadata_ownership_script(),
    );
    metadata_cleanup_result(&run_powershell(&script)?, "Start Menu shortcut")
}

#[cfg(any(not(windows), test))]
fn remove_start_menu_shortcut() -> Result<(bool, Option<String>), EngineError> {
    Ok((false, None))
}

#[cfg(all(windows, not(test)))]
fn remove_uninstall_entry() -> Result<(bool, Option<String>), EngineError> {
    let script = format!(
        "{}\n{}",
        portable_metadata_ownership_script(),
        r#"
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex'
for ($attempt = 0; $attempt -lt 8; $attempt++) {
  if (-not (Test-Path -LiteralPath $key -ErrorAction Stop)) {
    'absent'
    exit 0
  }
  if (-not (Get-OwnedPortableEntry)) { 'preserved'; exit 0 }
  try {
    Remove-Item -LiteralPath $key -Recurse -Force -ErrorAction Stop
  } catch {
    if ($attempt -eq 7) { throw }
  }
  if (-not (Test-Path -LiteralPath $key -ErrorAction Stop)) {
    'removed'
    exit 0
  }
  Start-Sleep -Milliseconds 125
}
'remaining'
"#
    );
    metadata_cleanup_result(&run_powershell(&script)?, "Apps & Features entry")
}

#[cfg(any(not(windows), test))]
fn remove_uninstall_entry() -> Result<(bool, Option<String>), EngineError> {
    Ok((false, None))
}

fn dir_size_kb(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total / 1024
}

fn restore_previous_install(
    install_root: &Path,
    backup: &Path,
    had_previous: bool,
) -> Result<(), EngineError> {
    // Never delete the failed/new tree and then discover that the old tree we
    // promised to restore is gone. Missing rollback material is ambiguous and
    // must not emit positive rollback evidence.
    if had_previous && !backup.exists() {
        return Err(EngineError::Install(format!(
            "portable rollback backup is missing: {}",
            backup.display()
        )));
    }
    if install_root.exists() {
        remove_directory_all_with_retry("remove failed portable install", install_root)
            .map_err(|e| io_err("remove failed portable install", e))?;
    }
    if had_previous {
        rename_portable_dir("restore portable rollback backup", backup, install_root)?;
    }
    Ok(())
}

fn rollback_install_error(
    install_root: &Path,
    backup: &Path,
    had_previous: bool,
    observer: &mut PortableObserver<'_>,
    err: EngineError,
) -> EngineError {
    // Give the app layer a durable, pre-rename marker before the only backup is
    // consumed. The rollback itself still proceeds if bookkeeping fails: disk
    // safety wins, and RollbackCompleted gets a second chance to persist truth.
    let intent_error = observer(PortableBoundary::BeforeRollback {
        install_root: install_root.to_path_buf(),
        backup: backup.to_path_buf(),
        had_previous,
    })
    .err();
    match restore_previous_install(install_root, backup, had_previous) {
        Ok(()) => {
            let restored = if had_previous {
                "previous install was restored"
            } else {
                "new install was removed and the absent state was restored"
            };
            let completion = observer(PortableBoundary::RollbackCompleted {
                install_root: install_root.to_path_buf(),
                backup: backup.to_path_buf(),
                had_previous,
            });
            match (intent_error, completion) {
                (None, Ok(())) => EngineError::Install(format!("{err}; {restored}")),
                (Some(intent_err), Ok(())) => EngineError::Install(format!(
                    "{err}; {restored}, but recording rollback intent failed: {intent_err}"
                )),
                (_, Err(evidence_err)) => EngineError::Install(format!(
                    "{err}; {restored}, but recording rollback evidence failed: {evidence_err}"
                )),
            }
        }
        Err(rollback_err) => {
            EngineError::Install(format!("{err}; rollback failed: {rollback_err}"))
        }
    }
}

fn health_check_portable_install(
    install_root: &Path,
    launch: bool,
    keep_running: bool,
    usb_integrity_transaction: bool,
) -> Result<bool, EngineError> {
    let exe = installed_app_exe(install_root).ok_or_else(|| {
        EngineError::Install(format!(
            "portable health check failed: no app entry executable (ChatGPT.exe / Codex.exe) in {}",
            install_root.display()
        ))
    })?;
    if !launch {
        return Ok(false);
    }
    ensure_portable_codex_startup_compatibility_with_usb_integrity_mode(
        install_root,
        usb_integrity_transaction,
    )?;
    // Spawn alone is not enough: a broken payload can exit immediately after
    // CreateProcess succeeds. Require a short liveness window, then leave the
    // process running (this path is the post-install relaunch).
    match spawn_and_require_liveness(hidden_command(&exe), PORTABLE_LIVENESS_WINDOW) {
        Ok(LivenessResult::Survived { child }) => {
            if keep_running {
                // Intentionally leak the Child handle so the relaunched app
                // keeps running after the manager drops the wait loop.
                std::mem::forget(child);
                Ok(true)
            } else {
                // The launch was only a health check. Close the whole Electron
                // process tree so an update cannot open an app that was closed
                // beforehand.
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(EngineError::Install(format!(
                            "portable health check cleanup failed: Codex is still running from {}",
                            install_root.display()
                        )));
                    }
                    // A closing Electron parent may replace itself with another
                    // process. Use bounded close slices and rescan the exact root
                    // between them instead of trusting one PID snapshot.
                    close_codex_gracefully_for_root(remaining.as_secs().clamp(1, 5), install_root)?;
                    if !codex_running_for_root(install_root)? {
                        break;
                    }
                }
                drop(child);
                Ok(false)
            }
        }
        Ok(LivenessResult::ExitedEarly { code }) => Err(EngineError::Install(format!(
            "portable health check failed: entry executable exited immediately after launch (exit={})",
            code.map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string())
        ))),
        Err(err) => Err(EngineError::Install(format!(
            "portable health check launch failed: {}",
            err.message()
        ))),
    }
}

pub fn install_portable_from_msix(
    msix_path: &Path,
    install_root: &Path,
    relaunch: bool,
) -> Result<PortableInstallReport, EngineError> {
    let root = install_root.display();
    log::info!("portable install start install_root={root}");
    match install_portable_from_msix_inner(msix_path, install_root, true, relaunch) {
        Ok(report) => {
            let root = &report.install_root;
            log::info!("portable install completed install_root={root}");
            Ok(report)
        }
        Err(err) => {
            log::error!(
                "portable install failed install_root={} error={err}",
                install_root.display()
            );
            Err(err)
        }
    }
}

/// Rename boundary markers for crash-recovery callbacks and fault injection.
/// Path-carrying variants let the app layer persist a durable transaction log
/// with the real staging/backup locations chosen by this install.
#[derive(Debug, Clone)]
pub enum PortableBoundary {
    /// Persist ownership before extraction can leave a partial work directory.
    BeforePrepare {
        install_root: PathBuf,
        payload: PathBuf,
        backup: PathBuf,
        had_previous: bool,
    },
    /// About to move the current install aside. `payload` is the staged new tree;
    /// `backup` is where the old install will go (if any).
    BeforeMoveOld {
        install_root: PathBuf,
        payload: PathBuf,
        backup: PathBuf,
        had_previous: bool,
    },
    /// Old install is at `backup`; install path is empty.
    AfterMoveOld {
        install_root: PathBuf,
        payload: PathBuf,
        backup: PathBuf,
        had_previous: bool,
    },
    BeforeMoveNew {
        install_root: PathBuf,
        payload: PathBuf,
        backup: PathBuf,
        had_previous: bool,
    },
    /// New payload is at install root.
    AfterMoveNew {
        install_root: PathBuf,
        backup: PathBuf,
        had_previous: bool,
    },
    /// A failure chose rollback; persist that intent before consuming backup.
    BeforeRollback {
        install_root: PathBuf,
        backup: PathBuf,
        had_previous: bool,
    },
    /// A later failure was fully rolled back. The install root now matches its
    /// pre-operation state (the old tree was restored, or a fresh tree removed).
    RollbackCompleted {
        install_root: PathBuf,
        backup: PathBuf,
        had_previous: bool,
    },
}

pub type PortableObserver<'a> = dyn FnMut(PortableBoundary) -> Result<(), EngineError> + 'a;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortableFault {
    BeforeMoveOld,
    AfterMoveOld,
    OnMoveNew,
    AfterMoveNew,
}

thread_local! {
    static PORTABLE_FAULT: std::cell::Cell<Option<PortableFault>> =
        const { std::cell::Cell::new(None) };
}

/// Install a one-shot fault for the next portable install rename sequence.
pub fn inject_portable_fault(fault: Option<PortableFault>) {
    PORTABLE_FAULT.with(|cell| cell.set(fault));
}

fn take_portable_fault() -> Option<PortableFault> {
    PORTABLE_FAULT.with(|cell| cell.take())
}

fn portable_fault_err(boundary: &str) -> EngineError {
    EngineError::Io(format!("injected portable fault at {boundary}"))
}

fn install_portable_from_msix_inner(
    msix_path: &Path,
    install_root: &Path,
    manage_process: bool,
    relaunch: bool,
) -> Result<PortableInstallReport, EngineError> {
    install_portable_from_msix_with_observer(
        msix_path,
        install_root,
        manage_process,
        relaunch,
        &mut |_| Ok(()),
    )
}

/// Like the normal portable install path, but notifies `observer` at each
/// rename boundary so callers can persist a crash-recovery transaction log.
pub fn install_portable_from_msix_with_observer(
    msix_path: &Path,
    install_root: &Path,
    manage_process: bool,
    relaunch: bool,
    observer: &mut PortableObserver<'_>,
) -> Result<PortableInstallReport, EngineError> {
    install_portable_from_msix_with_observer_options(
        msix_path,
        install_root,
        PortableInstallOptions::legacy(manage_process, relaunch),
        observer,
    )
}

/// Portable installer with independently controlled launch and shell side
/// effects.  USB callers use this entry point so installation never starts an
/// unconfigured Codex process and never creates a direct-launch shortcut.
pub fn install_portable_from_msix_with_observer_options(
    msix_path: &Path,
    install_root: &Path,
    options: PortableInstallOptions,
    observer: &mut PortableObserver<'_>,
) -> Result<PortableInstallReport, EngineError> {
    install_portable_from_msix_with_observer_options_and_progress(
        msix_path,
        install_root,
        options,
        observer,
        None,
    )
}

/// Portable installer variant that reports bytes while the verified archive is
/// unpacked.  The ordinary API above intentionally remains unchanged for
/// callers that do not need UI progress.
pub fn install_portable_from_msix_with_observer_options_and_progress(
    msix_path: &Path,
    install_root: &Path,
    options: PortableInstallOptions,
    observer: &mut PortableObserver<'_>,
    progress: Option<&PortableExtractionProgressObserver<'_>>,
) -> Result<PortableInstallReport, EngineError> {
    let install_parent = install_root.parent().unwrap_or(install_root);
    fs::create_dir_all(install_parent).map_err(|e| io_err("create install parent", e))?;
    let operation_id = uuid::Uuid::new_v4();
    let work_dir = install_parent
        .join(".codex-app-manager-staging")
        .join(format!("portable-{operation_id}"));
    let backup = install_parent.join(format!("Codex.rollback-{operation_id}"));
    let had_previous = install_root.exists();
    observer(PortableBoundary::BeforePrepare {
        install_root: install_root.to_path_buf(),
        payload: work_dir.join("payload"),
        backup: backup.clone(),
        had_previous,
    })?;
    if work_dir.exists() {
        fs::remove_dir_all(&work_dir).map_err(|e| io_err("clear portable staging", e))?;
    }
    fs::create_dir_all(&work_dir).map_err(|e| io_err("create portable staging", e))?;

    let prepared = match prepare_portable_payload(
        msix_path,
        &work_dir,
        install_root,
        options.usb_entry_shim.as_deref(),
        progress,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            return Err(match cleanup_portable_work_dir(&work_dir) {
                Ok(()) => error,
                Err(cleanup) => EngineError::Install(format!(
                    "{error}; portable staging cleanup also failed: {cleanup}"
                )),
            });
        }
    };
    let payload = prepared.payload_dir;
    let mut notes = Vec::new();

    if options.close_running {
        close_codex_gracefully_for_root(30, install_root)?;
    }

    let fault = take_portable_fault();

    if let Err(error) = observer(PortableBoundary::BeforeMoveOld {
        install_root: install_root.to_path_buf(),
        payload: payload.clone(),
        backup: backup.clone(),
        had_previous,
    }) {
        let _ = cleanup_portable_work_dir(&work_dir);
        return Err(error);
    }
    if fault == Some(PortableFault::BeforeMoveOld) {
        let _ = cleanup_portable_work_dir(&work_dir);
        return Err(portable_fault_err("before-move-old"));
    }

    if had_previous {
        rename_portable_dir("move current install to rollback", install_root, &backup)?;
    }

    // Observer must persist OldMoved. On failure: restore previous install when
    // possible so we never leave an empty root without a recovery path.
    if let Err(obs_err) = observer(PortableBoundary::AfterMoveOld {
        install_root: install_root.to_path_buf(),
        payload: payload.clone(),
        backup: backup.clone(),
        had_previous,
    }) {
        let _ = cleanup_portable_work_dir(&work_dir);
        return Err(rollback_install_error(
            install_root,
            &backup,
            had_previous,
            observer,
            obs_err,
        ));
    }
    if fault == Some(PortableFault::AfterMoveOld) {
        // Leave the crash window intact for recovery tests (no auto-rollback).
        return Err(portable_fault_err("after-move-old"));
    }

    if let Err(error) = observer(PortableBoundary::BeforeMoveNew {
        install_root: install_root.to_path_buf(),
        payload: payload.clone(),
        backup: backup.clone(),
        had_previous,
    }) {
        let _ = cleanup_portable_work_dir(&work_dir);
        return Err(rollback_install_error(
            install_root,
            &backup,
            had_previous,
            observer,
            error,
        ));
    }
    if fault == Some(PortableFault::OnMoveNew) {
        let _ = cleanup_portable_work_dir(&work_dir);
        return Err(rollback_install_error(
            install_root,
            &backup,
            had_previous,
            observer,
            portable_fault_err("on-move-new"),
        ));
    }

    match rename_portable_dir("install portable payload", &payload, install_root) {
        Ok(()) => {
            if let Err(obs_err) = observer(PortableBoundary::AfterMoveNew {
                install_root: install_root.to_path_buf(),
                backup: backup.clone(),
                had_previous,
            }) {
                // Payload is already at install_root; leave for recovery.
                log::error!("portable observer failed after move-new: {obs_err}");
                return Err(obs_err);
            }
        }
        Err(err) => {
            return Err(rollback_install_error(
                install_root,
                &backup,
                had_previous,
                observer,
                err,
            ));
        }
    }

    if fault == Some(PortableFault::AfterMoveNew) {
        let _ = cleanup_portable_work_dir(&work_dir);
        return Err(rollback_install_error(
            install_root,
            &backup,
            had_previous,
            observer,
            portable_fault_err("after-move-new"),
        ));
    }

    let relaunched = match health_check_portable_install(
        install_root,
        options.launch_health_check,
        options.launch_health_check && options.relaunch,
        options.usb_entry_shim.is_some(),
    ) {
        Ok(relaunched) => relaunched,
        Err(err) => {
            let _ = cleanup_portable_work_dir(&work_dir);
            return Err(rollback_install_error(
                install_root,
                &backup,
                had_previous,
                observer,
                err,
            ));
        }
    };

    let (shortcut_created, uninstall_entry_created) = if options.create_shell_metadata {
        let shortcut_created = match create_start_menu_shortcut(install_root) {
            Ok(created) => created,
            Err(err) => {
                notes.push(format!("Start menu shortcut was not created: {err}"));
                false
            }
        };
        let uninstall_entry_created = match register_uninstall_entry(
            install_root,
            &prepared.identity.version,
            dir_size_kb(install_root),
        ) {
            Ok(created) => created,
            Err(err) => {
                notes.push(format!(
                    "Apps & Features uninstall entry was not created: {err}"
                ));
                false
            }
        };
        (shortcut_created, uninstall_entry_created)
    } else {
        notes.push(
            "USB edition keeps launch and uninstall entry points inside the guarded bundle; direct shell metadata was intentionally skipped."
                .to_string(),
        );
        (false, false)
    };

    let installed_exe = installed_app_exe(install_root);
    let mut backup_path = None;
    if had_previous && backup.exists() {
        match fs::remove_dir_all(&backup) {
            Ok(()) => {}
            Err(err) => {
                notes.push(format!(
                    "Portable rollback backup could not be removed after successful install: {err}"
                ));
                backup_path = Some(backup.to_string_lossy().into_owned());
            }
        }
    }

    if let Err(error) = cleanup_portable_work_dir(&work_dir) {
        notes.push(format!(
            "Portable staging cleanup could not finish after installation: {error}"
        ));
    }

    let version = read_codex_app_version_from_install_root(install_root)
        .unwrap_or_else(|| prepared.identity.version.clone());

    Ok(PortableInstallReport {
        success: true,
        install_root: install_root.to_string_lossy().into_owned(),
        executable_path: installed_exe.map(|exe| exe.to_string_lossy().into_owned()),
        version,
        backup_path,
        shortcut_created,
        uninstall_entry_created,
        relaunched,
        message: "Portable Codex install completed.".to_string(),
        notes,
    })
}

/// Return the user-profile paths that belong to the Codex desktop/CLI
/// installation. The first entries (`~/.codex` and `~/.agents/skills`) are
/// shared with Codex CLI/agent tooling; the other entries are desktop/AppX
/// caches. They are only used after the user explicitly confirms a full
/// uninstall. In particular, this list never walks a broad `%LOCALAPPDATA%` tree
/// or follows an arbitrary glob.
fn codex_user_data_paths() -> Result<Vec<PathBuf>, EngineError> {
    let mut paths = Vec::new();
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));

    if let Some(home) = home {
        let home = PathBuf::from(home);
        paths.push(home.join(".codex"));
        // The bundled capability pack installs user-scoped Skills here. Keep
        // it in the same explicit purge contract as ~/.codex so a local
        // Codex/Skills uninstall does not leave the pack behind. The USB
        // source tree is outside the user profile and is never selected here.
        paths.push(home.join(".agents").join("skills"));
    }

    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local_app_data);
        // USB manager builds keep the active Codex profile outside the normal
        // user home so it survives app updates. Include that exact CODEX_HOME
        // in full uninstall and verify it is gone before reporting success.
        paths.push(local.join("CodexAppManager").join("usb-codex-home"));
        // Windows can retain the per-user AppX data directory after
        // Remove-AppxPackage, especially when a package was moved between
        // volumes.  Only direct children with the exact OpenAI.Codex family
        // prefix are eligible.
        let package_root = local.join("Packages");
        validate_cleanup_path(&package_root)?;
        match fs::read_dir(&package_root) {
            Ok(entries) => {
                for entry in entries {
                    let entry =
                        entry.map_err(|error| io_err("enumerate Codex AppX data", error))?;
                    let path = entry.path();
                    let metadata = match fs::symlink_metadata(&path) {
                        Ok(metadata) => metadata,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(io_err("inspect Codex AppX data", error)),
                    };
                    if !metadata.is_dir() || metadata.file_type().is_symlink() {
                        continue;
                    }
                    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    if name.eq_ignore_ascii_case("OpenAI.Codex_2p2nqsd0c76g0") {
                        paths.push(path);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_err("enumerate Codex AppX data", error)),
        }
        // These are desktop runtime caches written by the OpenAI package.  A
        // separate `Codex\\Logs` path is used instead of deleting the whole
        // `%LOCALAPPDATA%\\Codex` parent because other tools may store data
        // alongside it.
        paths.push(local.join("OpenAI").join("Codex"));
        paths.push(local.join("Codex").join("Logs"));
        // CodexAppxDataBackups contains the write-ahead recovery journal and
        // verified pre-removal copies.  It is product recovery evidence, not
        // ordinary profile data.  The USB manager deletes that exact PFN
        // subtree only from its deferred finalizer, after AppX volume/policy
        // cleanup has reached a verified terminal state.  Removing it here
        // would make a later partial-cleanup message falsely claim that the
        // evidence was retained.
    }

    if let Some(app_data) = std::env::var_os("APPDATA") {
        let roaming = PathBuf::from(app_data);
        paths.push(roaming.join("OpenAI").join("Codex"));
        paths.push(roaming.join("Codex"));
    }

    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Reject junctions/reparse points on every existing ancestor before a scoped
/// user-data deletion. `symlink_metadata` on the leaf alone does not protect
/// against e.g. a redirected Programs or Packages parent. Unknown access is not
/// absence. The caller still owns selection of the exact permitted target.
pub fn validate_cleanup_path(path: &Path) -> Result<(), EngineError> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(EngineError::Install(format!(
            "unsafe cleanup path: {}",
            path.display()
        )));
    }
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                #[cfg(windows)]
                let reparse = {
                    use std::os::windows::fs::MetadataExt;
                    metadata.file_attributes() & 0x400 != 0
                };
                #[cfg(not(windows))]
                let reparse = false;
                if metadata.file_type().is_symlink() || reparse {
                    return Err(EngineError::Install(format!(
                        "cleanup refuses reparse point: {}",
                        ancestor.display()
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_err("inspect cleanup ancestor", error)),
        }
    }
    Ok(())
}

/// Remove one user-data path without following a symbolic link.  Windows can
/// keep a handle to an AppX cache for a short time after package removal, so
/// use the same bounded retry primitive as portable installation cleanup and
/// verify the postcondition before returning success.
fn remove_user_data_path(
    path: &Path,
    recover: Option<fn(&Path) -> Result<(), String>>,
) -> Result<bool, EngineError> {
    validate_cleanup_path(path)?;
    let removal = if recover.is_some() {
        // A USB bundle can resolve and retry the actual blocked entry. Do not
        // repeatedly scan the entire profile before handing it that work.
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => fs::remove_dir_all(path).map(|_| true),
            Ok(_) => fs::remove_file(path).map(|_| true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    } else {
        remove_path_with_retry("purge user data", path)
    };
    match removal {
        Ok(removed) => Ok(removed),
        Err(error) => {
            let detail = format!("清理用户目录 {} 失败：{error}", path.display());
            if let Some(recover) = recover.filter(|_| is_transient_windows_fs_error(&error)) {
                recover(path).map_err(|reason| EngineError::Io(format!("{detail}；{reason}")))?;
                Ok(true)
            } else {
                Err(EngineError::Io(detail))
            }
        }
    }
}

/// Remove the user's Codex data directories (sign-in, sessions, config and
/// desktop/AppX caches). Returns whether anything was actually deleted.
/// Shared by the portable and MSIX uninstall paths so both honor the "don't
/// keep my data" choice identically. A missing path is idempotent; an existing
/// path that cannot be removed is surfaced so the UI cannot claim a clean
/// uninstall and can offer a retry.
pub fn purge_codex_user_data(notes: &mut Vec<String>) -> Result<bool, EngineError> {
    purge_codex_user_data_with_recovery(notes, None)
}

/// A bundle may retry a blocked, explicitly selected tree using its existing
/// handle-based remover. Target validation and the final absence check stay here.
pub fn purge_codex_user_data_with_recovery(
    notes: &mut Vec<String>,
    recover: Option<fn(&Path) -> Result<(), String>>,
) -> Result<bool, EngineError> {
    let paths = codex_user_data_paths()?;
    if paths.is_empty() {
        notes.push("User data purge requested but home directory was not available.".to_string());
        return Ok(false);
    }

    let mut removed_any = false;
    let mut busy_path = None;
    for path in paths {
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                // A permission/IO error is not the same as an absent path.
                // Returning it lets the caller surface a partial cleanup and
                // offer a retry instead of claiming that the data was purged.
                return Err(io_err("inspect Codex user data", error));
            }
        }
        log::warn!("purging Codex user data path={}", path.display());
        match remove_user_data_path(&path, recover) {
            Ok(true) => {
                removed_any = true;
                notes.push(format!("Removed Codex user data: {}", path.display()));
            }
            Ok(false) => {}
            Err(error) if recover.is_some() && error.to_string().contains("0xc0000043") => {
                busy_path.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(error) = busy_path { return Err(error); }
    // A scanner or another process can recreate a profile directory after its
    // removal. Verify the complete set once more before telling the caller
    // that the destructive purge finished.
    for path in codex_user_data_paths()? {
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(io_err(
                    "verify Codex user data purge",
                    io::Error::new(
                        io::ErrorKind::Other,
                        format!("path still exists after removal: {}", path.display()),
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_err("verify Codex user data purge", error)),
        }
    }
    Ok(removed_any)
}

/// Ancillary-only cleanup after the portable app tree is already gone (or
/// never existed). Retries Start Menu shortcut + Apps & Features entry removal
/// without touching an install directory. Optional user-data purge.
pub fn cleanup_portable_metadata(
    purge_user_data: bool,
) -> Result<PortableUninstallReport, EngineError> {
    let mut notes = Vec::new();
    let removed_shortcut = match remove_start_menu_shortcut() {
        Ok((removed, note)) => {
            notes.extend(note);
            removed
        }
        Err(err) => {
            notes.push(format!("Start Menu shortcut cleanup failed: {err}"));
            false
        }
    };
    let removed_uninstall_entry = match remove_uninstall_entry() {
        Ok((removed, note)) => {
            notes.extend(note);
            removed
        }
        Err(err) => {
            notes.push(format!(
                "Apps & Features uninstall entry cleanup failed: {err}"
            ));
            false
        }
    };
    // User-data purge is ancillary: a failure must not abort the whole cleanup
    // report (matches the MSIX uninstall path — partial success + recovery CTA).
    let purged_user_data = if purge_user_data {
        match purge_codex_user_data(&mut notes) {
            Ok(purged) => purged,
            Err(err) => {
                notes.push(format!("User data cleanup failed: {err}"));
                false
            }
        }
    } else {
        false
    };
    let partial = notes.iter().any(|note| note.contains("cleanup failed"));
    Ok(PortableUninstallReport {
        success: true,
        partial,
        install_root: String::new(),
        removed_files: false,
        removed_shortcut,
        removed_uninstall_entry,
        purged_user_data,
        message: if partial {
            "Portable metadata cleanup completed with warnings.".to_string()
        } else {
            "Portable metadata cleanup completed.".to_string()
        },
        notes,
    })
}

pub fn uninstall_portable(
    install_root: &Path,
    purge_user_data: bool,
) -> Result<PortableUninstallReport, EngineError> {
    let path = install_root.display();
    log::info!("portable uninstall start path={path}");
    close_codex_gracefully_for_root(30, install_root)?;

    let removed_files = remove_install_path_with_process_recovery(install_root)
        .map_err(|e| io_err("remove portable install", e))?;

    let mut meta = cleanup_portable_metadata(purge_user_data)?;
    // Preserve install-root context on the combined report.
    meta.install_root = install_root.to_string_lossy().into_owned();
    meta.removed_files = removed_files;
    meta.message = if meta.partial {
        "Portable Codex uninstall completed with cleanup warnings.".to_string()
    } else {
        "Portable Codex uninstall completed.".to_string()
    };
    let path = &meta.install_root;
    log::info!("portable uninstall completed path={path}");
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use zip::write::SimpleFileOptions;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);
    static TEST_ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn canonical_temp_dir() -> PathBuf {
        let temp = std::env::temp_dir();
        #[cfg(windows)]
        {
            temp
        }
        #[cfg(not(windows))]
        {
            fs::canonicalize(&temp).unwrap_or(temp)
        }
    }

    fn temp_test_dir(name: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            canonical_temp_dir().join(format!("codex-portable-{name}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn patch_startup_fixture(root: &Path, usb: bool) -> Result<bool, EngineError> {
        let path = root.join("resources/app.asar");
        let mut scan = path
            .is_file()
            .then(|| startup_asar_scan(&path, usb, false, None, false))
            .transpose()?;
        ensure_portable_codex_startup_compatibility_inner(root, root, usb, None, scan.as_mut())
    }

    fn validate_usb_runtime_fixture(root: &Path, applied: bool) -> Result<(), EngineError> {
        let path = root.join("resources/app.asar");
        let version =
            read_codex_app_version_from_install_root(root).unwrap_or_else(|| "unknown".into());
        let scan = startup_asar_scan(&path, true, false, Some(&version), false)?;
        validate_required_usb_runtime_patches(root, Some(&scan), &version, applied)
    }

    #[test]
    fn staged_notify_requires_unique_structure_and_preserves_the_original_validator() {
        use runtime_261120::{NOTIFY_READY, NOTIFY_START};
        let root = temp_test_dir("staged-notify-structure");
        let path = root.join("app.asar");
        let rule = runtime_261117::PATCHES.iter().find(|rule| rule.2 == "cua-notify-unwrap").unwrap().0;
        let function = std::str::from_utf8(rule).unwrap()
            .replace("a$", "validateIds").replace("aB", "eventX").replace("aW", "fileX").replace("aL", "previousX");
        let declarations = r#"let previousX="--previous-notify",eventX="turn-ended",fileX=/^codex-computer-use(?:-arm64)?\.exe$/i;"#;
        let valid = format!("{declarations}{function}");
        let scan = || AsarPatchScan::read(&path, vec![NOTIFY_READY, NOTIFY_START]).unwrap();
        for input in [function.clone(), valid.repeat(2), valid.replace("JSON.parse", "other.parse"), String::new()] {
            fs::write(&path, &input).unwrap();
            assert!(prepare_staged_notify(&mut scan()).is_err());
            assert_eq!(fs::read(&path).unwrap(), input.as_bytes());
        }
        fs::write(&path, &valid).unwrap();
        assert!(prepare_staged_notify(&mut scan()).unwrap());
        let changed = fs::read_to_string(&path).unwrap();
        assert_eq!(valid.len(), changed.len());
        assert!(changed.contains("validateIds(e)?e:null"));
        assert!(!prepare_staged_notify(&mut scan()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), changed);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn byte_search_finds_matches_crossing_the_read_buffer_boundary() {
        let root = temp_test_dir("byte-search-boundary");
        let path = root.join("archive.bin");
        let offset = (EXTRACTION_COPY_BUFFER_BYTES - 3) as u64;
        let mut bytes = vec![b'x'; offset as usize];
        bytes.extend_from_slice(b"boundary-marker");
        let second = bytes.len() as u64;
        bytes.extend_from_slice(b"boundary-marker");
        fs::write(&path, bytes).unwrap();

        let mut scan =
            AsarPatchScan::read(&path, vec![b"boundary-marker", b"marker", b"new-marker"]).unwrap();
        assert_eq!(scan.offsets(b"boundary-marker"), &[offset, second]);
        scan.patch(offset + 5, b"new").unwrap();
        assert_eq!(scan.offsets(b"boundary-marker"), &[second]);
        assert_eq!(scan.offsets(b"new-marker"), &[offset + 5]);
        assert_eq!(scan.offsets(b"marker"), &[offset + 9, second + 9]);

        fs::remove_dir_all(root).unwrap();
    }

    fn fake_pe_image(subsystem: u16) -> Vec<u8> {
        let mut bytes = vec![0_u8; 0x300];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x80 + 20..0x80 + 22].copy_from_slice(&0xE0_u16.to_le_bytes());
        let optional = 0x80 + 24;
        bytes[optional..optional + 2].copy_from_slice(&0x20B_u16.to_le_bytes());
        bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
        bytes
    }

    fn fake_pe_image_with_electron_asar_hash(hash: &str) -> Vec<u8> {
        fn write_u16(bytes: &mut [u8], offset: usize, value: u16) {
            bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        }
        fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        fn write_resource_name(bytes: &mut [u8], root: usize, offset: usize, value: &str) {
            let encoded = value.encode_utf16().collect::<Vec<_>>();
            write_u16(bytes, root + offset, encoded.len() as u16);
            for (index, unit) in encoded.into_iter().enumerate() {
                write_u16(bytes, root + offset + 2 + index * 2, unit);
            }
        }

        let mut bytes = vec![0_u8; 0x1200];
        bytes[..2].copy_from_slice(b"MZ");
        write_u32(&mut bytes, 0x3c, 0x80);
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        write_u16(&mut bytes, 0x80 + 6, 1);
        write_u16(&mut bytes, 0x80 + 20, 0xf0);
        let optional = 0x80 + 24;
        write_u16(&mut bytes, optional, 0x20b);
        write_u32(&mut bytes, optional + 108, 16);
        write_u32(&mut bytes, optional + 112 + 2 * 8, 0x1000);
        write_u32(&mut bytes, optional + 112 + 2 * 8 + 4, 0x800);
        let section = optional + 0xf0;
        write_u32(&mut bytes, section + 8, 0x1000);
        write_u32(&mut bytes, section + 12, 0x1000);
        write_u32(&mut bytes, section + 16, 0x1000);
        write_u32(&mut bytes, section + 20, 0x200);

        let root = 0x200;
        write_u16(&mut bytes, root + 12, 1);
        write_u32(&mut bytes, root + 16, 0x8000_0100);
        write_u32(&mut bytes, root + 20, 0x8000_0020);
        write_u16(&mut bytes, root + 0x20 + 12, 1);
        write_u32(&mut bytes, root + 0x20 + 16, 0x8000_0120);
        write_u32(&mut bytes, root + 0x20 + 20, 0x8000_0040);
        write_u16(&mut bytes, root + 0x40 + 14, 1);
        write_u32(&mut bytes, root + 0x40 + 16, 1033);
        write_u32(&mut bytes, root + 0x40 + 20, 0x60);
        write_u32(&mut bytes, root + 0x60, 0x1200);

        let resource = serde_json::to_vec(&serde_json::json!([{
            "file": "resources\\app.asar",
            "alg": "SHA256",
            "value": hash,
        }]))
        .unwrap();
        write_u32(&mut bytes, root + 0x60 + 4, resource.len() as u32);
        bytes[root + 0x60 + 16..root + 0x60 + 20].copy_from_slice(&0u32.to_le_bytes());
        bytes[0x400..0x400 + resource.len()].copy_from_slice(&resource);
        write_resource_name(&mut bytes, root, 0x100, "INTEGRITY");
        write_resource_name(&mut bytes, root, 0x120, "ELECTRONASAR");
        bytes
    }

    fn fake_asar_archive_with_member(member: &[u8]) -> Vec<u8> {
        let block_size = member.len().max(1);
        let blocks = member
            .chunks(block_size)
            .map(sha256_hex)
            .collect::<Vec<_>>();
        let json = serde_json::to_vec(&serde_json::json!({
            "files": {
                "bootstrap.js": {
                    "size": member.len(),
                    "offset": "0",
                    "integrity": {
                        "algorithm": "SHA256",
                        "hash": sha256_hex(member),
                        "blockSize": block_size,
                        "blocks": blocks,
                    }
                }
            }
        }))
        .unwrap();
        let padded_json_len = (json.len() + 3) & !3;
        let header_size = 8 + padded_json_len;
        let mut archive = Vec::with_capacity(8 + header_size + member.len());
        archive.extend_from_slice(&4u32.to_le_bytes());
        archive.extend_from_slice(&(header_size as u32).to_le_bytes());
        archive.extend_from_slice(&((header_size - 4) as u32).to_le_bytes());
        archive.extend_from_slice(&(json.len() as u32).to_le_bytes());
        archive.extend_from_slice(&json);
        archive.resize(16 + padded_json_len, 0);
        archive.extend_from_slice(member);
        archive
    }

    fn fake_asar_archive_with_named_member(member_path: &str, member: &[u8]) -> Vec<u8> {
        let block_size = member.len().max(1);
        let mut entry = serde_json::json!({
            "size": member.len(),
            "offset": "0",
            "integrity": {
                "algorithm": "SHA256",
                "hash": sha256_hex(member),
                "blockSize": block_size,
                "blocks": member.chunks(block_size).map(sha256_hex).collect::<Vec<_>>(),
            }
        });
        for part in member_path.split('/').rev() {
            entry = serde_json::json!({ "files": { (part): entry } });
        }
        let json = serde_json::to_vec(&entry).unwrap();
        let padded_json_len = (json.len() + 3) & !3;
        let header_size = 8 + padded_json_len;
        let mut archive = Vec::with_capacity(8 + header_size + member.len());
        archive.extend_from_slice(&4u32.to_le_bytes());
        archive.extend_from_slice(&(header_size as u32).to_le_bytes());
        archive.extend_from_slice(&((header_size - 4) as u32).to_le_bytes());
        archive.extend_from_slice(&(json.len() as u32).to_le_bytes());
        archive.extend_from_slice(&json);
        archive.resize(16 + padded_json_len, 0);
        archive.extend_from_slice(member);
        archive
    }

    struct UsbIntegrityFixture {
        bundle_root: PathBuf,
        install_root: PathBuf,
        old_core: Vec<u8>,
        new_core: Vec<u8>,
        old_overlay: Vec<u8>,
        new_overlay: Vec<u8>,
        asar_header_sha256: String,
    }

    fn usb_integrity_fixture(name: &str) -> UsbIntegrityFixture {
        let bundle_root = temp_test_dir(name);
        let install_root = bundle_root.join("apps").join("Codex");
        fs::create_dir_all(install_root.join("resources")).unwrap();
        let shim = b"trusted USB entry shim";
        fs::write(bundle_root.join("CodexEntryShim.exe"), shim).unwrap();
        fs::write(install_root.join("ChatGPT.exe"), shim).unwrap();
        fs::write(
            install_root.join("AppxManifest.xml"),
            r#"<Package><Applications><Application Executable="ChatGPT.exe" /></Applications></Package>"#,
        )
        .unwrap();
        let app_asar = install_root.join("resources").join("app.asar");
        fs::write(
            &app_asar,
            fake_asar_archive_with_member(b"USB fixture payload"),
        )
        .unwrap();
        let asar_header_sha256 = app_asar_header_sha256(&app_asar).unwrap();
        let old_core = fake_pe_image_with_electron_asar_hash(&"a".repeat(64));
        let old_core_sha256 = sha256_hex(&old_core);
        let shim_sha256 = sha256_hex(shim);
        let old_overlay = serde_json::to_vec_pretty(&UsbEntryOverlay {
            schema_version: USB_ENTRY_OVERLAY_SCHEMA,
            entry_executable: "ChatGPT.exe".to_string(),
            original_executable: USB_ENTRY_ORIGINAL_EXE.to_string(),
            original_sha256: old_core_sha256.clone(),
            shim_sha256,
            aliases: Vec::new(),
        })
        .unwrap();
        fs::write(install_root.join(USB_ENTRY_ORIGINAL_EXE), &old_core).unwrap();
        fs::write(install_root.join(USB_ENTRY_OVERLAY_FILE), &old_overlay).unwrap();

        let mut new_core = old_core.clone();
        assert_eq!(
            patch_pe_electron_asar_integrity(&mut new_core, &asar_header_sha256).unwrap(),
            Some(true)
        );
        let new_core_sha256 = sha256_hex(&new_core);
        let new_overlay =
            derive_usb_overlay_with_core_hash(&old_overlay, &old_core_sha256, &new_core_sha256)
                .unwrap();
        UsbIntegrityFixture {
            bundle_root,
            install_root,
            old_core,
            new_core,
            old_overlay,
            new_overlay,
            asar_header_sha256,
        }
    }

    fn prepare_usb_integrity_recovery(fixture: &UsbIntegrityFixture) {
        let core_backup = integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP);
        let overlay_backup =
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP);
        write_new_synced_file(&core_backup, &fixture.old_core, "test core backup").unwrap();
        write_new_synced_file(&overlay_backup, &fixture.old_overlay, "test overlay backup")
            .unwrap();
        let journal = UsbIntegrityRecoveryJournal {
            schema_version: USB_INTEGRITY_RECOVERY_SCHEMA,
            old_core_sha256: sha256_hex(&fixture.old_core),
            new_core_sha256: sha256_hex(&fixture.new_core),
            old_overlay_sha256: sha256_hex(&fixture.old_overlay),
            new_overlay_sha256: sha256_hex(&fixture.new_overlay),
            asar_header_sha256: fixture.asar_header_sha256.clone(),
        };
        let journal_bytes = serde_json::to_vec_pretty(&journal).unwrap();
        replace_file_atomically(
            &integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL),
            &journal_bytes,
        )
        .unwrap();
    }

    fn assert_usb_fixture_state(fixture: &UsbIntegrityFixture, new: bool) {
        let (core, overlay) = if new {
            (&fixture.new_core, &fixture.new_overlay)
        } else {
            (&fixture.old_core, &fixture.old_overlay)
        };
        assert_eq!(
            fs::read(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE))
                .unwrap()
                .as_slice(),
            core.as_slice()
        );
        assert_eq!(
            fs::read(fixture.install_root.join(USB_ENTRY_OVERLAY_FILE))
                .unwrap()
                .as_slice(),
            overlay.as_slice()
        );
    }

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("test environment lock")
    }

    #[test]
    #[ignore = "requires original and installed Windows 26.1111.21308 ASARs"]
    fn actual_261111_member_index_matches_full_scan() {
        for var in ["USB_TEST_ORIGINAL_ASAR", "USB_TEST_APPLIED_ASAR"] {
            let path = PathBuf::from(std::env::var_os(var).unwrap());
            let full = startup_asar_scan(&path, true, true, None, false).unwrap();
            let ranges = startup_member_ranges(&path).unwrap();
            let bytes: u64 = ranges.iter().map(|r| r.end - r.start).sum();
            let start = Instant::now();
            let scoped = startup_asar_scan(&path, true, true, Some("26.1111.21308"), false).unwrap();
            assert_eq!(full.patterns, scoped.patterns);
            assert_eq!(full.offsets, scoped.offsets);
            println!(
                "{var}: {} patterns, {} members, {bytes} bytes, {:?}",
                scoped.patterns.len(),
                ranges.len(),
                start.elapsed()
            );
        }
    }

    #[test]
    fn fixed_width_asar_patch_refreshes_member_integrity_hashes() {
        let root = temp_test_dir("asar-integrity-refresh");
        let app_asar = root.join("app.asar");
        let original = b"abcdefghijklmnop";
        let block_size = 8usize;
        let blocks = original
            .chunks(block_size)
            .map(sha256_hex)
            .collect::<Vec<_>>();
        let json = serde_json::to_vec(&serde_json::json!({
            "files": {
                "startup.js": {
                    "size": original.len(),
                    "offset": "0",
                    "integrity": {
                        "algorithm": "SHA256",
                        "hash": sha256_hex(original),
                        "blockSize": block_size,
                        "blocks": blocks,
                    }
                }
            }
        }))
        .unwrap();
        let padded_json_len = (json.len() + 3) & !3;
        let header_size = 8 + padded_json_len;
        let data_offset = 8 + header_size;
        let mut archive = Vec::with_capacity(data_offset + original.len());
        archive.extend_from_slice(&4u32.to_le_bytes());
        archive.extend_from_slice(&(header_size as u32).to_le_bytes());
        archive.extend_from_slice(&((header_size - 4) as u32).to_le_bytes());
        archive.extend_from_slice(&(json.len() as u32).to_le_bytes());
        archive.extend_from_slice(&json);
        archive.resize(16 + padded_json_len, 0);
        assert_eq!(archive.len(), data_offset);
        archive.extend_from_slice(original);
        fs::write(&app_asar, &archive).unwrap();

        patch_asar_bytes_in_place(&app_asar, data_offset as u64 + 2, b"XY").unwrap();

        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), archive.len());
        let header_json_len = u32::from_le_bytes(patched[12..16].try_into().unwrap()) as usize;
        let header: serde_json::Value =
            serde_json::from_slice(&patched[16..16 + header_json_len]).unwrap();
        let member_integrity = &header["files"]["startup.js"]["integrity"];
        let updated_member = b"abXYefghijklmnop";
        let whole_hash = sha256_hex(updated_member);
        let first_block_hash = sha256_hex(&updated_member[..block_size]);
        let second_block_hash = sha256_hex(&updated_member[block_size..]);
        assert_eq!(member_integrity["hash"].as_str(), Some(whole_hash.as_str()));
        assert_eq!(
            member_integrity["blocks"][0].as_str(),
            Some(first_block_hash.as_str())
        );
        assert_eq!(
            member_integrity["blocks"][1].as_str(),
            Some(second_block_hash.as_str())
        );
        assert_eq!(
            &patched[data_offset..data_offset + updated_member.len()],
            updated_member
        );
        fs::remove_dir_all(root).unwrap();
    }


    #[test]
    fn asar_integrity_refresh_skips_write_when_metadata_is_already_current() {
        let root = temp_test_dir("asar-integrity-noop");
        let app_asar = root.join("app.asar");
        let member = b"already valid";
        let archive = fake_asar_archive_with_member(member);
        let header_size = u64::from(u32::from_le_bytes(archive[4..8].try_into().unwrap()));
        let data_offset = 8 + header_size;
        fs::write(&app_asar, archive).unwrap();
        let mut permissions = fs::metadata(&app_asar).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&app_asar, permissions).unwrap();

        assert!(refresh_asar_file_integrity(&app_asar, data_offset, member.len()).is_ok());

        let mut permissions = fs::metadata(&app_asar).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&app_asar, permissions).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pe_electron_asar_integrity_hash_refresh_is_fixed_width_and_idempotent() {
        let original = "a".repeat(64);
        let expected = "b".repeat(64);
        let mut executable = fake_pe_image_with_electron_asar_hash(&original);

        assert_eq!(
            patch_pe_electron_asar_integrity(&mut executable, &expected).unwrap(),
            Some(true)
        );
        assert_eq!(
            patch_pe_electron_asar_integrity(&mut executable, &expected).unwrap(),
            Some(false)
        );

        let resource_size =
            u32::from_le_bytes(executable[0x264..0x268].try_into().unwrap()) as usize;
        let resource = &executable[0x400..0x400 + resource_size];
        let value_span = electron_asar_integrity_value_spans(resource).unwrap();
        assert_eq!(value_span.len(), 1);
        assert_eq!(&resource[value_span[0].clone()], expected.as_bytes());
        assert_eq!(executable.len(), 0x1200);
    }

    #[test]
    fn electron_asar_resource_key_matches_windows_runtime_path_rules() {
        let record = |path: &str| {
            serde_json::to_vec(&serde_json::json!([{
                "file": path,
                "alg": "SHA256",
                "value": "a".repeat(64),
            }]))
            .unwrap()
        };

        assert!(electron_asar_integrity_value_spans(&record("resources\\app.asar")).is_ok());
        assert!(electron_asar_integrity_value_spans(&record("RESOURCES\\APP.ASAR")).is_ok());
        assert!(electron_asar_integrity_value_spans(&record("resources/app.asar")).is_err());
        assert!(electron_asar_integrity_value_spans(&record("resources/app.asar\\")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn recovery_file_classifier_rejects_windows_reparse_attribute() {
        assert!(!has_windows_reparse_attribute(0));
        assert!(has_windows_reparse_attribute(0x400));
        assert!(has_windows_reparse_attribute(0x400 | 0x20));
    }

    #[test]
    fn usb_integrity_transaction_commits_pair_and_is_idempotent() {
        let fixture = usb_integrity_fixture("integrity-commit");
        let mut no_fault = |_| Ok(());
        commit_usb_integrity_transaction_with(
            &fixture.install_root,
            &fixture.old_core,
            &fixture.new_core,
            &fixture.old_overlay,
            &fixture.new_overlay,
            &fixture.asar_header_sha256,
            &mut no_fault,
        )
        .unwrap();
        assert_usb_fixture_state(&fixture, true);
        assert!(
            !integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
        );
        assert!(!integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP).exists());
        assert!(!integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP).exists());

        let core_modified = fs::metadata(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE))
            .unwrap()
            .modified()
            .unwrap();
        let overlay_modified = fs::metadata(fixture.install_root.join(USB_ENTRY_OVERLAY_FILE))
            .unwrap()
            .modified()
            .unwrap();
        assert!(!refresh_embedded_asar_integrity(&fixture.install_root, true).unwrap());
        assert_eq!(
            fs::metadata(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE))
                .unwrap()
                .modified()
                .unwrap(),
            core_modified
        );
        assert_eq!(
            fs::metadata(fixture.install_root.join(USB_ENTRY_OVERLAY_FILE))
                .unwrap()
                .modified()
                .unwrap(),
            overlay_modified
        );
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_recovery_rolls_back_interrupted_core_replace_then_retries() {
        let fixture = usb_integrity_fixture("integrity-crash-after-core");
        prepare_usb_integrity_recovery(&fixture);
        replace_file_atomically(
            &fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE),
            &fixture.new_core,
        )
        .unwrap();

        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert_usb_fixture_state(&fixture, false);
        assert!(installed_usb_codex_launch_exe(&fixture.install_root).is_ok());

        assert!(refresh_embedded_asar_integrity(&fixture.install_root, true).unwrap());
        assert_usb_fixture_state(&fixture, true);
        assert!(installed_usb_codex_launch_exe(&fixture.install_root).is_ok());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_recovery_restores_overlay_from_old_new_state() {
        let fixture = usb_integrity_fixture("integrity-old-new");
        prepare_usb_integrity_recovery(&fixture);
        replace_file_atomically(
            &fixture.install_root.join(USB_ENTRY_OVERLAY_FILE),
            &fixture.new_overlay,
        )
        .unwrap();

        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert_usb_fixture_state(&fixture, false);
        assert!(installed_usb_codex_launch_exe(&fixture.install_root).is_ok());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_overlay_write_failure_rolls_back_core_and_keeps_error_visible() {
        let fixture = usb_integrity_fixture("integrity-overlay-fail");
        let mut failed_overlay_once = false;
        let mut inject = |stage| {
            if stage == IntegrityReplaceStage::CommitOverlay && !failed_overlay_once {
                failed_overlay_once = true;
                Err(EngineError::Io(
                    "injected overlay replace failure".to_string(),
                ))
            } else {
                Ok(())
            }
        };
        let result = commit_usb_integrity_transaction_with(
            &fixture.install_root,
            &fixture.old_core,
            &fixture.new_core,
            &fixture.old_overlay,
            &fixture.new_overlay,
            &fixture.asar_header_sha256,
            &mut inject,
        );
        assert!(result.is_err());
        assert_usb_fixture_state(&fixture, false);
        assert!(
            !integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
        );
        assert!(refresh_embedded_asar_integrity(&fixture.install_root, true).unwrap());
        assert_usb_fixture_state(&fixture, true);
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_failed_rollback_preserves_journal_for_next_start() {
        let fixture = usb_integrity_fixture("integrity-rollback-fail");
        let mut inject = |stage| match stage {
            IntegrityReplaceStage::CommitOverlay | IntegrityReplaceStage::RestoreCore => {
                Err(EngineError::Io(format!("injected {stage:?} failure")))
            }
            _ => Ok(()),
        };
        assert!(commit_usb_integrity_transaction_with(
            &fixture.install_root,
            &fixture.old_core,
            &fixture.new_core,
            &fixture.old_overlay,
            &fixture.new_overlay,
            &fixture.asar_header_sha256,
            &mut inject,
        )
        .is_err());
        assert!(
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).is_file()
        );
        assert_eq!(
            fs::read(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE)).unwrap(),
            fixture.new_core
        );
        assert_eq!(
            fs::read(fixture.install_root.join(USB_ENTRY_OVERLAY_FILE)).unwrap(),
            fixture.old_overlay
        );

        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert_usb_fixture_state(&fixture, false);
        assert!(installed_usb_codex_launch_exe(&fixture.install_root).is_ok());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_recovery_rejects_corrupt_journal_without_touching_core() {
        let fixture = usb_integrity_fixture("integrity-corrupt-journal");
        prepare_usb_integrity_recovery(&fixture);
        fs::write(
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL),
            b"{not json",
        )
        .unwrap();

        assert!(recover_usb_codex_integrity_before_launch(&fixture.install_root, true).is_err());
        assert_usb_fixture_state(&fixture, false);
        assert!(
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
        );
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_recovery_rejects_malformed_hash_and_preserves_evidence() {
        let fixture = usb_integrity_fixture("integrity-malformed-hash");
        prepare_usb_integrity_recovery(&fixture);
        let journal_path =
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL);
        let mut journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        journal["oldCoreSha256"] = serde_json::Value::String("not-a-sha256".to_string());
        fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

        assert!(recover_usb_codex_integrity_before_launch(&fixture.install_root, true).is_err());
        assert_usb_fixture_state(&fixture, false);
        assert!(journal_path.exists());
        assert!(integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP).exists());
        assert!(integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP).exists());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_recovery_rejects_unknown_live_core_or_overlay_hashes() {
        for (name, unknown_file, bytes) in [
            (
                "integrity-unknown-core",
                USB_ENTRY_ORIGINAL_EXE,
                b"unrecognized core bytes".as_slice(),
            ),
            (
                "integrity-unknown-overlay",
                USB_ENTRY_OVERLAY_FILE,
                b"unrecognized overlay bytes".as_slice(),
            ),
        ] {
            let fixture = usb_integrity_fixture(name);
            prepare_usb_integrity_recovery(&fixture);
            let unknown_path = fixture.install_root.join(unknown_file);
            fs::write(&unknown_path, bytes).unwrap();

            assert!(
                recover_usb_codex_integrity_before_launch(&fixture.install_root, true).is_err()
            );
            assert_eq!(fs::read(&unknown_path).unwrap(), bytes);
            assert!(
                integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
            );
            assert!(integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP).exists());
            assert!(
                integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP).exists()
            );
            fs::remove_dir_all(fixture.bundle_root).unwrap();
        }
    }

    #[test]
    fn usb_launch_gate_rejects_unjournaled_core_mismatch_without_repair() {
        let fixture = usb_integrity_fixture("integrity-unjournaled-core-mismatch");
        let tampered_core = b"untrusted core without a recovery journal";
        fs::write(
            fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE),
            tampered_core,
        )
        .unwrap();
        assert!(
            !integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
        );

        // Match launch order: recovery handles only a valid journal or inert
        // orphan backups; the strict USB overlay gate remains authoritative.
        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert!(installed_usb_codex_launch_exe(&fixture.install_root).is_err());
        assert_eq!(
            fs::read(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE)).unwrap(),
            tampered_core
        );
        assert_eq!(
            fs::read(fixture.install_root.join(USB_ENTRY_OVERLAY_FILE)).unwrap(),
            fixture.old_overlay
        );
        assert!(
            !integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
        );
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn non_usb_portable_does_not_process_usb_recovery_marker_or_journal() {
        let fixture = usb_integrity_fixture("integrity-non-usb-marker");
        prepare_usb_integrity_recovery(&fixture);
        let core_path = fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE);
        let overlay_path = fixture.install_root.join(USB_ENTRY_OVERLAY_FILE);
        replace_file_atomically(&core_path, &fixture.new_core).unwrap();
        fs::write(
            &overlay_path,
            b"not-json; ordinary portable must ignore this",
        )
        .unwrap();
        let journal_path =
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL);
        let journal_before = fs::read(&journal_path).unwrap();
        let overlay_before = fs::read(&overlay_path).unwrap();
        let core_backup_path =
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP);
        let overlay_backup_path =
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP);
        let core_backup_before = fs::read(&core_backup_path).unwrap();
        let overlay_backup_before = fs::read(&overlay_backup_path).unwrap();

        // A same-named marker in an ordinary portable tree is not enough to
        // authorize recovery, compatibility refresh, or executable selection.
        recover_usb_codex_integrity_before_launch(&fixture.install_root, false).unwrap();
        ensure_portable_codex_startup_compatibility_with_usb_integrity_mode(
            &fixture.install_root,
            false,
        )
        .unwrap();
        let entry = installed_codex_launch_exe(&fixture.install_root).unwrap();

        assert_eq!(fs::read(&core_path).unwrap(), fixture.new_core);
        assert_eq!(fs::read(&overlay_path).unwrap(), overlay_before);
        assert_eq!(fs::read(&journal_path).unwrap(), journal_before);
        assert_eq!(fs::read(&core_backup_path).unwrap(), core_backup_before);
        assert_eq!(
            fs::read(&overlay_backup_path).unwrap(),
            overlay_backup_before
        );
        assert_eq!(entry, fixture.install_root.join("ChatGPT.exe"));
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn legacy_usb_integrity_recovers_without_requiring_direct_entry_overlay() {
        let fixture = usb_integrity_fixture("integrity-legacy-usb-mode");
        prepare_usb_integrity_recovery(&fixture);
        replace_file_atomically(
            &fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE),
            &fixture.new_core,
        )
        .unwrap();

        // Schema 2 USB bundles set require_usb_entry_overlay=false but still
        // have a validated USB context that authorizes transaction recovery.
        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert_usb_fixture_state(&fixture, false);
        assert!(installed_codex_launch_exe_for_usb_mode(&fixture.install_root).is_ok());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_recovery_rejects_missing_or_modified_backups_without_mutating_live_pair() {
        for (name, backup_name, remove_backup) in [
            (
                "integrity-missing-core-backup",
                USB_INTEGRITY_CORE_BACKUP,
                true,
            ),
            (
                "integrity-modified-overlay-backup",
                USB_INTEGRITY_OVERLAY_BACKUP,
                false,
            ),
        ] {
            let fixture = usb_integrity_fixture(name);
            prepare_usb_integrity_recovery(&fixture);
            let backup_path = integrity_file_path(&fixture.install_root, backup_name);
            if remove_backup {
                fs::remove_file(&backup_path).unwrap();
            } else {
                fs::write(&backup_path, b"tampered backup").unwrap();
            }

            assert!(
                recover_usb_codex_integrity_before_launch(&fixture.install_root, true).is_err()
            );
            assert_usb_fixture_state(&fixture, false);
            assert!(
                integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
            );
            assert_eq!(backup_path.exists(), !remove_backup);
            fs::remove_dir_all(fixture.bundle_root).unwrap();
        }
    }

    #[test]
    fn usb_integrity_recovery_rejects_non_regular_journal_and_backup_paths() {
        for (name, non_regular_name) in [
            (
                "integrity-non-regular-journal",
                USB_INTEGRITY_RECOVERY_JOURNAL,
            ),
            ("integrity-non-regular-backup", USB_INTEGRITY_CORE_BACKUP),
        ] {
            let fixture = usb_integrity_fixture(name);
            prepare_usb_integrity_recovery(&fixture);
            let path = integrity_file_path(&fixture.install_root, non_regular_name);
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();

            assert!(
                recover_usb_codex_integrity_before_launch(&fixture.install_root, true).is_err()
            );
            assert_usb_fixture_state(&fixture, false);
            assert!(path.is_dir());
            fs::remove_dir_all(fixture.bundle_root).unwrap();
        }
    }

    #[test]
    fn usb_integrity_cleanup_resumes_after_journal_was_removed() {
        let fixture = usb_integrity_fixture("integrity-cleanup-interrupted");
        let core_backup = integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP);
        let overlay_backup =
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP);
        fs::write(&core_backup, b"orphan core backup").unwrap();
        fs::create_dir(&overlay_backup).unwrap();

        assert!(recover_usb_codex_integrity_before_launch(&fixture.install_root, true).is_err());
        assert!(!core_backup.exists());
        assert!(overlay_backup.is_dir());
        assert_usb_fixture_state(&fixture, false);

        fs::remove_dir(&overlay_backup).unwrap();
        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert_usb_fixture_state(&fixture, false);
        assert!(!core_backup.exists());
        assert!(!overlay_backup.exists());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_backup_preparation_failure_does_not_mutate_live_files() {
        let fixture = usb_integrity_fixture("integrity-backup-fail");
        let overlay_backup =
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP);
        fs::create_dir(&overlay_backup).unwrap();
        let mut no_fault = |_| Ok(());
        assert!(commit_usb_integrity_transaction_with(
            &fixture.install_root,
            &fixture.old_core,
            &fixture.new_core,
            &fixture.old_overlay,
            &fixture.new_overlay,
            &fixture.asar_header_sha256,
            &mut no_fault,
        )
        .is_err());
        assert_usb_fixture_state(&fixture, false);
        assert!(
            !integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
        );
        assert!(!integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP).exists());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_recovery_cleans_orphan_backups_without_rewriting_committed_pair() {
        let fixture = usb_integrity_fixture("integrity-orphan-backups");
        fs::write(
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP),
            b"orphan core backup",
        )
        .unwrap();
        fs::write(
            integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP),
            b"orphan overlay backup",
        )
        .unwrap();
        let original_core_modified =
            fs::metadata(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE))
                .unwrap()
                .modified()
                .unwrap();

        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert_usb_fixture_state(&fixture, false);
        assert_eq!(
            fs::metadata(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE))
                .unwrap()
                .modified()
                .unwrap(),
            original_core_modified
        );
        assert!(!integrity_file_path(&fixture.install_root, USB_INTEGRITY_CORE_BACKUP).exists());
        assert!(!integrity_file_path(&fixture.install_root, USB_INTEGRITY_OVERLAY_BACKUP).exists());
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_integrity_new_new_recovery_only_cleans_transaction_files() {
        let fixture = usb_integrity_fixture("integrity-new-new-recovery");
        prepare_usb_integrity_recovery(&fixture);
        replace_file_atomically(
            &fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE),
            &fixture.new_core,
        )
        .unwrap();
        replace_file_atomically(
            &fixture.install_root.join(USB_ENTRY_OVERLAY_FILE),
            &fixture.new_overlay,
        )
        .unwrap();
        let core_modified = fs::metadata(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE))
            .unwrap()
            .modified()
            .unwrap();
        let overlay_modified = fs::metadata(fixture.install_root.join(USB_ENTRY_OVERLAY_FILE))
            .unwrap()
            .modified()
            .unwrap();

        recover_usb_codex_integrity_before_launch(&fixture.install_root, true).unwrap();
        assert_usb_fixture_state(&fixture, true);
        assert_eq!(
            fs::metadata(fixture.install_root.join(USB_ENTRY_ORIGINAL_EXE))
                .unwrap()
                .modified()
                .unwrap(),
            core_modified
        );
        assert_eq!(
            fs::metadata(fixture.install_root.join(USB_ENTRY_OVERLAY_FILE))
                .unwrap()
                .modified()
                .unwrap(),
            overlay_modified
        );
        assert!(
            !integrity_file_path(&fixture.install_root, USB_INTEGRITY_RECOVERY_JOURNAL).exists()
        );
        fs::remove_dir_all(fixture.bundle_root).unwrap();
    }

    #[test]
    fn usb_overlay_rejects_duplicate_original_hash_keys() {
        let hash = "a".repeat(64);
        let bytes = format!(
            r#"{{"schemaVersion":2,"entryExecutable":"ChatGPT.exe","originalExecutable":"CodexCore.dat","originalSha256":"{hash}","originalSha256":"{hash}","shimSha256":"{}","aliases":[]}}"#,
            "b".repeat(64)
        );
        assert!(unique_overlay_original_sha_span(bytes.as_bytes()).is_err());
    }

    #[test]
    fn older_pe_without_electron_asar_resource_remains_compatible() {
        let expected = "b".repeat(64);
        let mut executable = fake_pe_image(3);
        assert_eq!(
            patch_pe_electron_asar_integrity(&mut executable, &expected).unwrap(),
            None
        );
    }

    #[test]
    fn pe_rva_mapping_rejects_file_offset_overflow() {
        let sections = [PeSectionRange {
            virtual_address: 0,
            virtual_size: 8,
            raw_offset: u32::MAX,
            raw_size: 8,
        }];
        assert!(pe_rva_to_file_offset(1, &sections).is_err());
    }

    #[cfg(windows)]
    fn assert_powershell_parses(script: &str) {
        use std::process::{Command, Stdio};

        let parser = r#"[Console]::InputEncoding=[Text.UTF8Encoding]::new($false);[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false);$tokens=$null;$errors=$null;[void][System.Management.Automation.Language.Parser]::ParseInput([Console]::In.ReadToEnd(),[ref]$tokens,[ref]$errors);if($errors.Count -gt 0){$errors | Out-String | Write-Error;exit 1}"#;
        let mut child = Command::new(powershell_exe())
            .args(["-NoProfile", "-NonInteractive", "-Command", parser])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start PowerShell parser");
        child
            .stdin
            .take()
            .expect("PowerShell stdin")
            .write_all(script.as_bytes())
            .expect("write PowerShell script");
        let output = child
            .wait_with_output()
            .expect("wait for PowerShell parser");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn usb_profile_never_launches_or_publishes_a_direct_shell_entry() {
        assert_eq!(
            PortableInstallOptions::usb_offline(),
            PortableInstallOptions {
                close_running: false,
                launch_health_check: false,
                relaunch: false,
                create_shell_metadata: false,
                usb_entry_shim: None,
            }
        );
    }

    #[test]
    fn portable_startup_patch_is_fixed_width_and_idempotent() {
        let root = temp_test_dir("startup-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let original = b"header getCurrentPackageFamily bootstrap OT()?.getCurrentPackageFamily() await o.initialize(); trailer";
        fs::write(&app_asar, original).unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), original.len());
        assert!(!patched
            .windows(CODEX_ASAR_PACKAGE_FAMILY_CALL.len())
            .any(|window| window == CODEX_ASAR_PACKAGE_FAMILY_CALL));
        assert!(patched
            .windows(CODEX_ASAR_PACKAGE_FAMILY_PATCH_PREFIX.len())
            .any(|window| window == CODEX_ASAR_PACKAGE_FAMILY_PATCH_PREFIX));
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn codex_app_tools_mcp_uses_bundled_gui_node_and_preserves_other_settings() {
        let root = temp_test_dir("codex-app-tools-mcp");
        let resources = root.join("resources");
        let plugin_dir = resources.join("plugins/openai-bundled/plugins/codex-app-tools");
        let node_path = resources.join("cua_node").join("bin").join("node.exe");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::create_dir_all(node_path.parent().unwrap()).unwrap();
        fs::write(&node_path, fake_pe_image(3)).unwrap();
        let original = serde_json::json!({
            "mcpServers": {
                "codex_app": {
                    "command": "cmd.exe",
                    "args": ["/d", "/s", "/c", "call", "./scripts/launch_codex_app_tools_mcp.cmd", "./server.mjs"],
                    "cwd": ".",
                    "enabled": false,
                    "env_vars": { "EXAMPLE": "preserved" },
                    "approval_policy": "user"
                }
            },
            "pluginMetadata": { "keep": true }
        });
        fs::write(
            plugin_dir.join(".mcp.json"),
            serde_json::to_vec_pretty(&original).unwrap(),
        )
        .unwrap();

        let (sidecars_patched, node_subsystem) =
            patch_console_subsystem_executables(&root).unwrap();
        assert!(sidecars_patched);
        assert_eq!(node_subsystem, Some(2));
        assert!(patch_codex_app_tools_mcp_config(&root, &root, node_subsystem).unwrap());

        let patched: serde_json::Value =
            serde_json::from_slice(&fs::read(plugin_dir.join(".mcp.json")).unwrap()).unwrap();
        let server = &patched["mcpServers"]["codex_app"];
        assert_eq!(
            server["command"],
            serde_json::Value::String(node_path.to_string_lossy().into_owned())
        );
        assert_eq!(
            server["args"],
            serde_json::json!([plugin_dir.join("server.mjs").to_string_lossy().into_owned()])
        );
        assert_eq!(server["cwd"], ".");
        assert_eq!(server["enabled"], false);
        assert_eq!(server["env_vars"]["EXAMPLE"], "preserved");
        assert_eq!(server["approval_policy"], "user");
        assert_eq!(patched["pluginMetadata"]["keep"], true);

        assert!(!patch_codex_app_tools_mcp_config(&root, &root, Some(2)).unwrap());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_node_modules_path_restores_reported_encoded_components() {
        let input = Path::new(
            "cua_node/bin/node_modules/%40oai/%24package/prebuilds/win32-x64%2Barm64/file.node",
        );
        assert_eq!(
            restore_encoded_node_modules_path(input),
            Path::new(
                "cua_node/bin/node_modules/@oai/$package/prebuilds/win32-x64+arm64/file.node"
            )
        );
        assert_eq!(
            restore_encoded_node_modules_path(Path::new("assets/%40name/file.txt")),
            Path::new("assets/%40name/file.txt")
        );
    }

    #[test]
    fn feature_publish_guard_replacement_keeps_width_and_other_gates() {
        let replacement = fixed_width_patch_bytes(
            CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_CALL,
            CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT,
        );
        assert_eq!(
            replacement.len(),
            CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_CALL.len()
        );
        assert!(replacement.starts_with(CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT));
        assert!(
            replacement[CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT.len()..]
                .iter()
                .all(|byte| *byte == b' ')
        );
        assert!(!CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT
            .windows(b"statsig-disabled".len())
            .any(|window| window == b"statsig-disabled"));
        assert!(CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT
            .windows(b"ye.isLoading".len())
            .any(|window| window == b"ye.isLoading"));
        assert!(CODEX_ASAR_FEATURE_STATE_PUBLISH_GUARD_REPLACEMENT
            .windows(b"Ye.status===`loading`".len())
            .any(|window| window == b"Ye.status===`loading`"));
    }

    #[test]
    fn usb_gate_and_init_diagnostics_are_usb_scoped_and_idempotent() {
        let root = temp_test_dir("usb-gate-and-init-diagnostics");
        fs::create_dir_all(root.join("resources")).unwrap();
        let app_asar = root.join("resources").join("app.asar");
        let mut fixture = b"prefix:".to_vec();
        let mut expected = fixture.clone();
        for (call, replacement) in [
            (
                CODEX_ASAR_USB_GATE_DIAGNOSTIC_LOG_CALL,
                CODEX_ASAR_USB_GATE_DIAGNOSTIC_LOG_REPLACEMENT,
            ),
            (
                CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_CALL,
                CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_REPLACEMENT,
            ),
            (
                CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_CALL,
                CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_REPLACEMENT,
            ),
        ] {
            assert!(replacement.len() <= call.len());
            fixture.extend_from_slice(call);
            fixture.extend_from_slice(b":suffix:");
            expected.extend_from_slice(&fixed_width_patch_bytes(call, replacement));
            expected.extend_from_slice(b":suffix:");
        }
        fs::write(&app_asar, &fixture).unwrap();

        assert!(!patch_startup_fixture(&root, false).unwrap());
        assert_eq!(fs::read(&app_asar).unwrap(), fixture);
        assert!(patch_startup_fixture(&root, true).unwrap());
        assert_eq!(expected.len(), fixture.len());
        assert_eq!(fs::read(&app_asar).unwrap(), expected);
        assert!(!patch_startup_fixture(&root, true).unwrap());
        assert_eq!(fs::read(&app_asar).unwrap(), expected);
    }

    #[test]
    fn usb_init_v2_scope_repair_is_usb_scoped_and_idempotent() {
        let root = temp_test_dir("usb-init-v2-scope-repair");
        fs::create_dir_all(root.join("resources")).unwrap();
        let app_asar = root.join("resources").join("app.asar");
        let collector = b"r.push(t),n.set(e,r),e===n1l&&globalThis.__usbDiag?.([t.action,t.step,t.syncType,t.timestamp,t.statusCode,t.success],t.error)}}";
        let mut fixture = b"main:".to_vec();
        fixture.extend_from_slice(collector);
        fixture.extend_from_slice(b":renderer:");
        fixture.extend_from_slice(collector);
        fixture.extend_from_slice(b":writer:");
        fixture.extend_from_slice(CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_V2);
        fs::write(&app_asar, &fixture).unwrap();

        assert!(!patch_startup_fixture(&root, false).unwrap());
        assert_eq!(fs::read(&app_asar).unwrap(), fixture);
        assert!(patch_startup_fixture(&root, true).unwrap());
        let repaired = fs::read(&app_asar).unwrap();
        assert_eq!(repaired.len(), fixture.len());
        assert!(!repaired.windows(b"e===n1l".len()).any(|part| part == b"e===n1l"));
        assert_eq!(repaired.windows(CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_V3_HOOK.len())
            .filter(|part| *part == CODEX_ASAR_USB_INIT_DIAGNOSTIC_MARKERS_V3_HOOK).count(), 2);
        assert!(repaired.windows(CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_REPLACEMENT.len())
            .any(|part| part == CODEX_ASAR_USB_INIT_DIAGNOSTIC_WRITER_REPLACEMENT));
        assert!(!patch_startup_fixture(&root, true).unwrap());
        assert_eq!(fs::read(&app_asar).unwrap(), repaired);
    }

    #[test]
    fn usb_empty_initial_values_refresh_patch_is_scoped_and_idempotent() {
        let root = temp_test_dir("usb-empty-initial-values-refresh");
        fs::create_dir_all(root.join("resources")).unwrap();
        let app_asar = root.join("resources").join("app.asar");
        let mut fixture = b"main:".to_vec();
        fixture.extend_from_slice(CODEX_ASAR_USB_EMPTY_INIT_REFRESH_CALL);
        fixture.extend_from_slice(b":renderer:");
        fixture.extend_from_slice(CODEX_ASAR_USB_EMPTY_INIT_REFRESH_CALL);
        fs::write(&app_asar, &fixture).unwrap();

        assert!(!patch_startup_fixture(&root, false).unwrap());
        assert_eq!(fs::read(&app_asar).unwrap(), fixture);
        assert!(patch_startup_fixture(&root, true).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), fixture.len());
        assert_eq!(
            patched
                .windows(CODEX_ASAR_USB_EMPTY_INIT_REFRESH_REPLACEMENT.len())
                .filter(|part| *part == CODEX_ASAR_USB_EMPTY_INIT_REFRESH_REPLACEMENT)
                .count(),
            2
        );
        assert!(!patch_startup_fixture(&root, true).unwrap());
        assert_eq!(fs::read(&app_asar).unwrap(), patched);
    }

    #[test]
    fn usb_404token_work_route_patch_is_fixed_width_and_scoped_to_explicit_commands() {
        let replacement = fixed_width_patch_bytes(
            CODEX_ASAR_WORK_ROUTE_MODE_CALL,
            CODEX_ASAR_WORK_ROUTE_MODE_REPLACEMENT,
        );
        assert_eq!(
            replacement.len(),
            CODEX_ASAR_WORK_ROUTE_MODE_CALL.len()
        );
        assert!(replacement.starts_with(CODEX_ASAR_WORK_ROUTE_MODE_REPLACEMENT));
        assert!(replacement[CODEX_ASAR_WORK_ROUTE_MODE_REPLACEMENT.len()..]
            .iter()
            .all(|byte| *byte == b' '));
        for required in [
            &b"xh({hostId:Do,cwd:null,failClosed:!0})"[..],
            &b"Xm(c)"[..],
            &b"https://404token.xyz/v1"[..],
            &b"URL.parse(b)?.href.replace(/\\/+$/,'')"[..],
            &b"conversationDetailMode===`STEPS_COMMANDS`"[..],
            &b"p?.model_providers?.[p.model_provider]?.base_url"[..],
            &b"n?r!==`work`&&dy(e,`work`):v||KJt(e,`work`)"[..],
            &b"r!==`work`&&dy(e,`work`)"[..],
            &b"KJt(e,`work`)"[..],
            &b"s===`allowed`&&u.isLoading"[..],
        ] {
            assert!(CODEX_ASAR_WORK_ROUTE_MODE_REPLACEMENT
                .windows(required.len())
                .any(|window| window == required));
        }
    }

    #[test]
    fn usb_onboarding_detail_mode_patch_is_fixed_width_and_usb_scoped() {
        assert_eq!(
            CODEX_ASAR_ONBOARDING_DETAIL_MODE_CALL.len(),
            CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT.len()
        );
        assert!(CODEX_ASAR_ONBOARDING_DETAIL_MODE_CALL
            .windows(b"threadDetailLevel:ii".len())
            .any(|window| window == b"threadDetailLevel:ii"));
        assert!(CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT
            .windows(b"threadDetailLevel:ii".len())
            .all(|window| window != b"threadDetailLevel:ii"));
        assert_eq!(
            CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT
                .windows(b"threadDetailLevel:Yr".len())
                .filter(|window| *window == b"threadDetailLevel:Yr")
                .count(),
            2
        );
        for unchanged in [
            &b"fontSizes:{sans:Vc,code:Hc}"[..],
            &b"showFullAccessInComposer:!1"[..],
            &b"fontSizes:null"[..],
            &b"showFullAccessInComposer:!0"[..],
        ] {
            assert!(CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT
                .windows(unchanged.len())
                .any(|window| window == unchanged));
        }

        let root = temp_test_dir("codex-usb-onboarding-detail-mode-patch");
        let app_asar = root.join("resources/app.asar");
        fs::create_dir_all(app_asar.parent().unwrap()).unwrap();
        let mut fixture = b"prefix:".to_vec();
        fixture.extend_from_slice(CODEX_ASAR_ONBOARDING_DETAIL_MODE_CALL);
        fixture.extend_from_slice(b":suffix");
        fs::write(&app_asar, &fixture).unwrap();

        assert!(!patch_startup_fixture(&root, false).unwrap());
        assert_eq!(fs::read(&app_asar).unwrap(), fixture);

        assert!(patch_startup_fixture(&root, true).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), fixture.len());
        assert!(patched
            .windows(CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT.len())
            .any(|window| window == CODEX_ASAR_ONBOARDING_DETAIL_MODE_REPLACEMENT));
        assert!(patched.ends_with(b":suffix"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn usb_startup_discovery_and_login_patches_are_scoped_and_idempotent() {
        let root = temp_test_dir("usb-startup-discovery-login");
        let path = root.join("resources").join("app.asar");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let patches: &[(&[u8], &[u8])] = &[
            (CODEX_ASAR_USB_UI_MCP_DISCOVERY_CALL, CODEX_ASAR_USB_UI_MCP_DISCOVERY_REPLACEMENT),
            (CODEX_ASAR_USB_MCP_DISCOVERY_SYNC_CALL, CODEX_ASAR_USB_MCP_DISCOVERY_SYNC_REPLACEMENT),
            (CODEX_ASAR_USB_DURABLE_LOGIN_CLASSIFY_CALL, CODEX_ASAR_USB_DURABLE_LOGIN_CLASSIFY_REPLACEMENT),
            (CODEX_ASAR_USB_DURABLE_LOGIN_RECONNECT_CALL, CODEX_ASAR_USB_DURABLE_LOGIN_RECONNECT_REPLACEMENT),
        ];
        // A flat source fixture exercises the real startup caller without
        // manufacturing or verifying any archive integrity metadata.
        let mut original = b"plain-source-fixture:".to_vec();
        let mut expected = original.clone();
        for (call, replacement) in patches.iter().copied().chain(
            CODEX_ASAR_USB_IAB_VISIBILITY_PATCHES
                .iter()
                .map(|(call, replacement, _)| (*call, *replacement)),
        ) {
            assert!(replacement.len() <= call.len());
            original.extend_from_slice(call);
            original.push(b'\n');
            expected.extend_from_slice(&fixed_width_patch_bytes(call, replacement));
            expected.push(b'\n');
        }
        fs::write(&path, &original).unwrap();
        assert!(!patch_startup_fixture(&root, false).unwrap());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(patch_startup_fixture(&root, true).unwrap());
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(!patch_startup_fixture(&root, true).unwrap());
        assert_eq!(fs::read(&path).unwrap(), expected);
        fs::write(&path, b"unmatched upstream startup shape").unwrap();
        assert!(!patch_startup_fixture(&root, true).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"unmatched upstream startup shape");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn atomic_runtime_replace_supports_staging_temporary_long_paths() {
        use std::os::windows::ffi::OsStrExt;

        let root = temp_test_dir("atomic-staging-long-path");
        let mut directory = root.clone();
        while directory.as_os_str().encode_wide().count() < 215 {
            directory.push("staging");
        }
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("computer_use_client_base.js");
        let temporary = directory.join(
            ".computer_use_client_base.js.codex-usb-00000000-0000-4000-8000-000000000001.tmp",
        );
        // The real staging destination fits MAX_PATH; its temporary sibling does not.
        assert!(path.as_os_str().encode_wide().count() < 260);
        assert!(temporary.as_os_str().encode_wide().count() > 260);
        fs::write(&path, b"original runtime").unwrap();
        replace_file_atomically(&path, b"updated runtime").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"updated runtime");

        // The same production helper creates a transaction journal before it exists.
        let journal = directory.join("new-runtime-journal.json");
        replace_file_atomically(&journal, b"journal").unwrap();
        assert_eq!(fs::read(&journal).unwrap(), b"journal");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    fn required_usb_patch_fixture(new_version: bool, applied: bool) -> PathBuf {
        let root = temp_test_dir("required-usb-runtime-patches");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let mut pairs = if new_version {
            runtime_261111::PATCHES.to_vec()
        } else {
            CODEX_ASAR_USB_IAB_VISIBILITY_PATCHES.to_vec()
        };
        if !new_version {
            pairs.extend([
                (CODEX_ASAR_CUA_HELPER_RESOLVER_CALL, CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT, "resolver"),
                (CODEX_ASAR_CUA_NOTIFY_UNWRAP_CALL, CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT, "notify"),
            ]);
        }
        let mut contents = Vec::new();
        for (before, after, _) in pairs {
            contents.extend_from_slice(if applied { after } else { before });
            contents.push(b'\n');
        }
        fs::write(resources.join("app.asar"), contents).unwrap();
        let client = resources.join(CODEX_CUA_CLIENT_BASE);
        fs::create_dir_all(client.parent().unwrap()).unwrap();
        let (before, after) = if new_version {
            (CODEX_CUA_CAPTURE_261111_CALL, CODEX_CUA_CAPTURE_261111_REPLACEMENT)
        } else {
            (CODEX_CUA_CAPTURE_CALL, CODEX_CUA_CAPTURE_REPLACEMENT)
        };
        fs::write(client, if applied { after } else { before }).unwrap();
        root
    }

    #[test]
    fn required_usb_runtime_patches_accept_old_new_and_already_patched_shapes() {
        for new_version in [false, true] {
            for applied in [false, true] {
                let root = required_usb_patch_fixture(new_version, applied);
                validate_usb_runtime_fixture(&root, false).unwrap();
                let post = validate_usb_runtime_fixture(&root, true);
                assert_eq!(post.is_ok(), applied);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn required_usb_runtime_261117_checks_original_applied_and_missing_notify() {
        for version in ["26.1117.31558", "26.1117.41037"] {
            for applied in [false, true] {
                let root = required_usb_patch_fixture(true, applied);
                let asar = root.join("resources/app.asar");
                for omit_notify in [false, true] {
                    let mut bytes = Vec::new();
                    for &(before, after, label) in runtime_261117::PATCHES {
                        if omit_notify && label == "cua-notify-unwrap" {
                            continue;
                        }
                        bytes.extend_from_slice(if applied { after } else { before });
                        bytes.push(b'\n');
                    }
                    fs::write(&asar, bytes).unwrap();
                    let scan = startup_asar_scan(&asar, true, false, Some(version), false).unwrap();
                    let check = |post| validate_required_usb_runtime_patches(&root, Some(&scan), version, post);
                    if omit_notify {
                        assert!(check(false).unwrap_err().to_string().contains("cua-notify-unwrap"));
                        assert!(check(true).is_err());
                    } else {
                        check(false).unwrap();
                        assert_eq!(check(true).is_ok(), applied);
                    }
                }
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn new_usb_runtime_patches_apply_through_the_real_patcher_and_remain_idempotent() {
        let root = required_usb_patch_fixture(true, false);
        let asar = root.join("resources/app.asar");
        let bytes = fake_asar_archive_with_member(&fs::read(&asar).unwrap());
        fs::write(&asar, bytes).unwrap();
        assert!(ensure_portable_codex_startup_compatibility_with_usb_integrity_mode(&root, true).unwrap());
        validate_usb_runtime_fixture(&root, true).unwrap();
        let once = fs::read(&asar).unwrap();
        assert!(!ensure_portable_codex_startup_compatibility_with_usb_integrity_mode(&root, true).unwrap());
        assert_eq!(fs::read(&asar).unwrap(), once);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn required_usb_runtime_patches_reject_missing_iab_and_changed_cua_client() {
        let root = required_usb_patch_fixture(true, false);
        let asar = root.join("resources/app.asar");
        let bytes = fs::read(&asar).unwrap();
        let needle = runtime_261111::PATCHES.iter().find(|(_, _, label)| *label == "iab-command-await").unwrap().0;
        let offset = bytes.windows(needle.len()).position(|part| part == needle).unwrap();
        let mut missing = bytes.clone();
        missing.drain(offset..offset + needle.len());
        fs::write(&asar, missing).unwrap();
        let error = validate_usb_runtime_fixture(&root, false).unwrap_err();
        assert!(matches!(error, EngineError::RuntimeCompatibility(_)));
        assert!(error.to_string().contains("iab-command-await"));
        fs::write(&asar, bytes).unwrap();
        fs::write(root.join("resources").join(CODEX_CUA_CLIENT_BASE), "changed upstream client").unwrap();
        assert!(validate_usb_runtime_fixture(&root, false).unwrap_err()
            .to_string().contains("CUA screenshot activation"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn usb_missing_runtime_patch_stops_before_replacing_the_existing_install() {
        let root = temp_test_dir("usb-incompatible-upgrade");
        let install = root.join("Codex");
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join("previous-install.txt"), b"keep existing install").unwrap();
        let shim = root.join("CodexEntryShim.exe");
        fs::write(&shim, b"trusted test shim bytes").unwrap();
        let package = root.join("unsupported-fixture.msix");
        let mut zip = zip::ZipWriter::new(fs::File::create(&package).unwrap());
        for (name, bytes) in [
            ("AppxManifest.xml", br#"<Package><Identity Name="OpenAI.Codex" Publisher="CN=X" Version="1.0.0.0" ProcessorArchitecture="x64"/><Applications><Application Id="App" Executable="app/ChatGPT.exe"/></Applications></Package>"#.as_slice()),
            ("app/ChatGPT.exe", b"test executable".as_slice()),
            ("app/resources/app.asar", b"unsupported upstream shape".as_slice()),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        let mut options = PortableInstallOptions::usb_offline();
        options.usb_entry_shim = Some(shim);
        let mut boundaries = Vec::new();
        let result = install_portable_from_msix_with_observer_options(
            &package, &install, options, &mut |boundary| { boundaries.push(boundary); Ok(()) },
        );
        assert!(matches!(result, Err(EngineError::RuntimeCompatibility(_))));
        assert_eq!(boundaries.len(), 1);
        assert!(matches!(boundaries[0], PortableBoundary::BeforePrepare { .. }), "unsupported runtime must never reach a swap boundary");
        assert_eq!(fs::read(install.join("previous-install.txt")).unwrap(), b"keep existing install");
        assert_eq!(fs::read_dir(&install).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_pipe_cua_capture_patch_is_exact_and_idempotent() {
        let root = temp_test_dir("cua-foreground-capture");
        let path = root.join("resources").join(CODEX_CUA_CLIENT_BASE);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("prefix {CODEX_CUA_CAPTURE_CALL} suffix")).unwrap();
        assert!(!patch_startup_fixture(&root, false).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("prefix {CODEX_CUA_CAPTURE_CALL} suffix"));
        assert!(patch_startup_fixture(&root, true).unwrap());
        let patched = fs::read_to_string(&path).unwrap();
        assert_eq!(patched, format!("prefix {CODEX_CUA_CAPTURE_REPLACEMENT} suffix"));
        assert!(!patch_codex_cua_foreground_capture(&root).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), patched);
        fs::write(&path, "new SDK client shape").unwrap();
        assert!(!patch_codex_cua_foreground_capture(&root).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "new SDK client shape");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn native_pipe_cua_notify_unwrap_patch_is_fixed_width_and_idempotent() {
        let root = temp_test_dir("cua-notify-unwrap-patch");
        let path = root.join("app.asar");
        let mut original = b"prefix:".to_vec();
        original.extend_from_slice(CODEX_ASAR_CUA_NOTIFY_UNWRAP_CALL);
        original.extend_from_slice(b":suffix");
        fs::write(&path, &original).unwrap();
        let mut scan = startup_asar_scan(&path, false, false, None, false).unwrap();
        assert_eq!(
            patch_all_fixed_width_calls(&mut scan, CODEX_ASAR_CUA_NOTIFY_UNWRAP_CALL,
                CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT, "cua-notify-test").unwrap(),
            1
        );
        let patched = fs::read(&path).unwrap();
        let mut expected = b"prefix:".to_vec();
        expected.extend_from_slice(CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT);
        expected.extend_from_slice(b":suffix");
        assert_eq!(patched, expected);
        assert_eq!(patched.len(), original.len());
        assert_eq!(
            patch_all_fixed_width_calls(&mut scan, CODEX_ASAR_CUA_NOTIFY_UNWRAP_CALL,
                CODEX_ASAR_CUA_NOTIFY_UNWRAP_REPLACEMENT, "cua-notify-test").unwrap(),
            0
        );
        assert_eq!(fs::read(&path).unwrap(), expected);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn native_pipe_cua_helper_resolver_override_is_fixed_width_and_preserves_default() {
        let replacement = fixed_width_patch_bytes(
            CODEX_ASAR_CUA_HELPER_RESOLVER_CALL,
            CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT,
        );
        assert_eq!(replacement.len(), CODEX_ASAR_CUA_HELPER_RESOLVER_CALL.len());
        assert!(replacement.starts_with(CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT));
        assert!(
            replacement[CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT.len()..]
                .iter()
                .all(|byte| *byte == b' ')
        );
        assert!(CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT
            .windows(b"process.env.OAI_SKY_WINDOWS_BIN".len())
            .any(|window| window == b"process.env.OAI_SKY_WINDOWS_BIN"));
        assert!(CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT
            .windows(
                b"Qe(e,[`bin/windows/codex-computer-use${process.arch[0]==`a`?`-arm64`:``}.exe`])"
                    .len()
            )
            .any(|window| {
                window == b"Qe(e,[`bin/windows/codex-computer-use${process.arch[0]==`a`?`-arm64`:``}.exe`])"
            }));
        assert!(CODEX_ASAR_CUA_HELPER_RESOLVER_REPLACEMENT
            .windows(b"component:`cua-helper`,executablePath:e".len())
            .any(|window| window == b"component:`cua-helper`,executablePath:e"));
    }

    #[test]
    fn codex_app_tools_mcp_leaves_unknown_launcher_shape_untouched() {
        let root = temp_test_dir("codex-app-tools-mcp-unknown");
        let resources = root.join("resources");
        let plugin_dir = resources.join("plugins/openai-bundled/plugins/codex-app-tools");
        fs::create_dir_all(&plugin_dir).unwrap();
        let config = serde_json::json!({
            "mcpServers": {
                "codex_app": {
                    "command": "custom-host.exe",
                    "args": ["./server.mjs"],
                    "cwd": "."
                }
            }
        });
        let bytes = serde_json::to_vec(&config).unwrap();
        let path = plugin_dir.join(".mcp.json");
        fs::write(&path, &bytes).unwrap();

        assert!(!patch_codex_app_tools_mcp_config(&root, &root, None).unwrap());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_console_spawn_patch_is_fixed_width_and_idempotent() {
        let root = temp_test_dir("console-spawn-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let original = b"header stdio:[`pipe`,`pipe`,`pipe`],env:this.options.env trailer";
        fs::write(&app_asar, original).unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), original.len());
        assert!(!patched
            .windows(CODEX_ASAR_CONSOLE_SPAWN_CALLS[0].0.len())
            .any(|window| window == CODEX_ASAR_CONSOLE_SPAWN_CALLS[0].0));
        assert!(patched
            .windows(CODEX_ASAR_CONSOLE_SPAWN_SENTINEL.len())
            .any(|window| window == CODEX_ASAR_CONSOLE_SPAWN_SENTINEL));
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_console_spawn_patch_covers_codex_cwd_shape() {
        let root = temp_test_dir("console-spawn-patch-cwd");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let call = CODEX_ASAR_CONSOLE_SPAWN_CALLS
            .iter()
            .find(|(needle, _)| needle.ends_with(b",cwd:this.options.cwd"))
            .expect("cwd patch shape");
        fs::write(
            &app_asar,
            [b"header ".as_slice(), call.0, b" trailer"].concat(),
        )
        .unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert!(!patched.windows(call.0.len()).any(|window| window == call.0));
        assert!(patched
            .windows(CODEX_ASAR_CONSOLE_SPAWN_CWD_SENTINEL.len())
            .any(|window| window == CODEX_ASAR_CONSOLE_SPAWN_CWD_SENTINEL));
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_generic_console_spawn_patch_is_fixed_width_and_idempotent() {
        let root = temp_test_dir("generic-console-spawn-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let (call, replacement) = CODEX_ASAR_GENERIC_SPAWN_CALLS[0];
        fs::write(
            &app_asar,
            [b"header ".as_slice(), call, b" trailer"].concat(),
        )
        .unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(
            patched.len(),
            b"header ".len() + call.len() + b" trailer".len()
        );
        assert!(!patched.windows(call.len()).any(|window| window == call));
        assert!(patched
            .windows(replacement.len())
            .any(|window| window == replacement));
        assert!(patched
            .windows(CODEX_ASAR_GENERIC_SPAWN_SENTINEL.len())
            .any(|window| window == CODEX_ASAR_GENERIC_SPAWN_SENTINEL));
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_generic_console_spawn_patch_keeps_windows_command_resolution() {
        let (original, replacement) = CODEX_ASAR_GENERIC_SPAWN_CALLS[0];
        assert!(replacement.len() <= original.len());
        assert!(replacement
            .windows(b"n.qn.resolve(e,{env:o})??e".len())
            .any(|window| window == b"n.qn.resolve(e,{env:o})??e"));
        assert!(replacement
            .windows(b"windowsHide:1".len())
            .any(|window| window == b"windowsHide:1"));
        assert!(replacement
            .windows(b"o.ComSpec".len())
            .any(|window| window == b"o.ComSpec"));
        assert!(replacement
            .windows(b"r?.stdin==null?".len())
            .any(|window| window == b"r?.stdin==null?"));
    }

    #[test]
    fn portable_console_subsystem_patch_is_fixed_width_and_idempotent() {
        let root = temp_test_dir("console-subsystem-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let nt_offset = 0x80_usize;
        let optional_offset = nt_offset + 24;
        let subsystem_offset = optional_offset + 68;
        let mut original = vec![0_u8; optional_offset + 0xf0];
        original[..2].copy_from_slice(b"MZ");
        original[0x3c..0x40].copy_from_slice(&(nt_offset as u32).to_le_bytes());
        original[nt_offset..nt_offset + 4].copy_from_slice(b"PE\0\0");
        original[nt_offset + 20..nt_offset + 22].copy_from_slice(&0xf0_u16.to_le_bytes());
        original[optional_offset..optional_offset + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
        original[subsystem_offset..subsystem_offset + 2].copy_from_slice(&3_u16.to_le_bytes());
        for name in CODEX_CONSOLE_SUBSYSTEM_EXECUTABLES {
            let path = resources.join(name);
            fs::create_dir_all(path.parent().expect("sidecar parent")).unwrap();
            fs::write(path, &original).unwrap();
        }
        let code_mode_host = resources.join("codex-code-mode-host.exe");
        fs::write(&code_mode_host, &original).unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        for name in CODEX_CONSOLE_SUBSYSTEM_EXECUTABLES {
            let patched = fs::read(resources.join(name)).unwrap();
            assert_eq!(patched.len(), original.len());
            assert_eq!(read_u16_le(&patched, subsystem_offset), Some(2));
        }
        let unchanged_code_mode_host = fs::read(&code_mode_host).unwrap();
        assert_eq!(unchanged_code_mode_host, original);
        assert_eq!(
            read_u16_le(&unchanged_code_mode_host, subsystem_offset),
            Some(3),
            "Code Mode host must not be rewritten by the sidecar compatibility patch"
        );
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_startup_does_not_rewrite_unverified_gui_code_mode_host() {
        let root = temp_test_dir("preserve-unverified-gui-code-mode-host");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let host_path = resources.join("codex-code-mode-host.exe");
        let gui_host = fake_pe_image(2);
        fs::write(&host_path, &gui_host).unwrap();

        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());
        assert_eq!(fs::read(&host_path).unwrap(), gui_host);
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pe_subsystem_patch_rejects_unknown_optional_header_magic() {
        let root = temp_test_dir("unknown-pe-optional-magic");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("sidecar.exe");
        let mut image = fake_pe_image(3);
        image[0x80 + 24..0x80 + 26].copy_from_slice(&0x9999_u16.to_le_bytes());
        fs::write(&path, &image).unwrap();

        assert_eq!(
            patch_console_subsystem_executable(&path).unwrap(),
            (false, None)
        );
        assert_eq!(fs::read(&path).unwrap(), image);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pe_subsystem_patch_accepts_pe32_optional_header_magic() {
        let root = temp_test_dir("pe32-optional-magic");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("sidecar.exe");
        let mut image = fake_pe_image(3);
        image[0x80 + 24..0x80 + 26].copy_from_slice(&0x10b_u16.to_le_bytes());
        fs::write(&path, &image).unwrap();

        assert_eq!(
            patch_console_subsystem_executable(&path).unwrap(),
            (true, Some(2))
        );
        let patched = fs::read(&path).unwrap();
        assert_eq!(patched.len(), image.len());
        assert_eq!(read_u16_le(&patched, 0x80 + 24 + 68), Some(2));
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_updater_patch_is_fixed_width_when_package_query_is_absent() {
        let root = temp_test_dir("updater-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let original = b"header getCurrentPackageFamily bootstrap await o.initialize(); trailer";
        fs::write(&app_asar, original).unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), original.len());
        assert!(!patched
            .windows(CODEX_ASAR_UPDATER_CALLS[0].len())
            .any(|window| window == CODEX_ASAR_UPDATER_CALLS[0]));
        assert!(patched
            .windows(CODEX_ASAR_UPDATER_PATCH_PREFIX.len())
            .any(|window| window == CODEX_ASAR_UPDATER_PATCH_PREFIX));
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_updater_patches_all_native_package_family_queries() {
        let root = temp_test_dir("native-package-family-updater-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let native_call = CODEX_ASAR_NATIVE_PACKAGE_FAMILY_CALL;
        let original = [
            b"header getCurrentPackageFamily updater ".as_slice(),
            native_call,
            b".trim();if(!e)return; middle ".as_slice(),
            native_call,
            b".trim())return; trailer".as_slice(),
        ]
        .concat();
        fs::write(&app_asar, &original).unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), original.len());
        assert!(!patched
            .windows(native_call.len())
            .any(|window| window == native_call));
        assert_eq!(
            patched
                .windows(CODEX_ASAR_NATIVE_PACKAGE_FAMILY_PATCH_PREFIX.len())
                .filter(|window| *window == CODEX_ASAR_NATIVE_PACKAGE_FAMILY_PATCH_PREFIX)
                .count(),
            2
        );
        assert!(!ensure_portable_codex_startup_compatibility(&root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unrelated_console_patch_does_not_skip_updater_bootstrap_patch() {
        let root = temp_test_dir("independent-updater-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let console_call = CODEX_ASAR_CONSOLE_SPAWN_CALLS[0].0;
        let original = [
            b"header getCurrentPackageFamily bootstrap ".as_slice(),
            CODEX_ASAR_UPDATER_CALLS[0],
            b" ".as_slice(),
            console_call,
            b" trailer".as_slice(),
        ]
        .concat();
        fs::write(&app_asar, &original).unwrap();

        assert!(ensure_portable_codex_startup_compatibility(&root).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), original.len());
        assert!(!patched
            .windows(CODEX_ASAR_UPDATER_CALLS[0].len())
            .any(|window| window == CODEX_ASAR_UPDATER_CALLS[0]));
        assert!(patched
            .windows(CODEX_ASAR_UPDATER_PATCH_PREFIX.len())
            .any(|window| window == CODEX_ASAR_UPDATER_PATCH_PREFIX));
        assert!(patched
            .windows(CODEX_ASAR_CONSOLE_SPAWN_SENTINEL.len())
            .any(|window| window == CODEX_ASAR_CONSOLE_SPAWN_SENTINEL));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_i18n_patch_enables_bundled_chinese_and_is_idempotent() {
        let root = temp_test_dir("i18n-patch");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let original =
            b"other get(`enable_i18n`,!0) webview zh-CN get(`enable_i18n`,!1) locale bundle";
        fs::write(&app_asar, original).unwrap();

        assert!(ensure_portable_codex_locale_compatibility(&root, Some("zh-CN"), false).unwrap());
        let patched = fs::read(&app_asar).unwrap();
        assert_eq!(patched.len(), original.len());
        assert!(!patched
            .windows(b"get(`enable_i18n`,!1)".len())
            .any(|window| window == b"get(`enable_i18n`,!1)"));
        assert!(
            patched
                .windows(b"get(`enable_i18n`,!0)".len())
                .filter(|window| *window == b"get(`enable_i18n`,!0)")
                .count()
                >= 2
        );
        assert!(!ensure_portable_codex_locale_compatibility(&root, Some("zh-CN"), false).unwrap());
        assert!(!ensure_portable_codex_locale_compatibility(&root, Some("en"), false).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_i18n_patch_refreshes_embedded_asar_integrity() {
        let root = temp_test_dir("i18n-asar-integrity");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let member = b"existing get(`enable_i18n`,!0) default get(`enable_i18n`,!1)";
        fs::write(&app_asar, fake_asar_archive_with_member(member)).unwrap();
        let executable = root.join("ChatGPT.exe");
        let header_hash = app_asar_header_sha256(&app_asar).unwrap();
        fs::write(
            &executable,
            fake_pe_image_with_electron_asar_hash(&header_hash),
        )
        .unwrap();
        fs::write(
            root.join("AppxManifest.xml"),
            r#"<Package><Applications><Application Executable="ChatGPT.exe" /></Applications></Package>"#,
        )
        .unwrap();

        assert!(ensure_portable_codex_locale_compatibility(&root, Some("zh-CN"), false).unwrap());
        let header_hash = app_asar_header_sha256(&app_asar).unwrap();
        let mut executable = fs::read(&executable).unwrap();
        assert_eq!(
            patch_pe_electron_asar_integrity(&mut executable, &header_hash).unwrap(),
            Some(false)
        );
        assert!(!ensure_portable_codex_locale_compatibility(&root, Some("zh-CN"), false).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_i18n_patch_updates_usb_core_hash_and_overlay_record() {
        let root = temp_test_dir("i18n-usb-asar-integrity");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let app_asar = resources.join("app.asar");
        let member = b"default get(`enable_i18n`,!1)";
        fs::write(&app_asar, fake_asar_archive_with_member(member)).unwrap();
        let executable = root.join(USB_ENTRY_ORIGINAL_EXE);
        let header_hash = app_asar_header_sha256(&app_asar).unwrap();
        fs::write(
            &executable,
            fake_pe_image_with_electron_asar_hash(&header_hash),
        )
        .unwrap();
        let overlay_path = root.join(USB_ENTRY_OVERLAY_FILE);
        fs::write(
            &overlay_path,
            serde_json::to_vec(&UsbEntryOverlay {
                schema_version: USB_ENTRY_OVERLAY_SCHEMA,
                entry_executable: "ChatGPT.exe".to_string(),
                original_executable: USB_ENTRY_ORIGINAL_EXE.to_string(),
                original_sha256: crate::download::sha256_file(&executable).unwrap(),
                shim_sha256: "0".repeat(64),
                aliases: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();

        assert!(ensure_portable_codex_locale_compatibility(&root, Some("zh-CN"), true).unwrap());
        let header_hash = app_asar_header_sha256(&app_asar).unwrap();
        let mut executable_bytes = fs::read(&executable).unwrap();
        assert_eq!(
            patch_pe_electron_asar_integrity(&mut executable_bytes, &header_hash).unwrap(),
            Some(false)
        );
        let overlay: UsbEntryOverlay =
            serde_json::from_slice(&fs::read(&overlay_path).unwrap()).unwrap();
        assert_eq!(
            overlay.original_sha256,
            crate::download::sha256_file(&executable).unwrap()
        );
        assert!(!ensure_portable_codex_locale_compatibility(&root, Some("zh-CN"), true).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_shell_ownership_record_merges_paths_without_credentials() {
        let _env_lock = test_env_lock();
        let root = temp_test_dir("shell-ownership");
        let local = root.join("LocalAppData");
        let previous = std::env::var_os("LOCALAPPDATA");
        std::env::set_var("LOCALAPPDATA", &local);

        let install_root_a = root.join("apps/Codex-a");
        let install_root_b = root.join("apps/Codex-b");
        let shortcut_a = root.join("shell/Codex.lnk");
        let shortcut_b = root.join("shell/ChatGPT.lnk");
        record_portable_shell_ownership(&install_root_a, &shortcut_a).unwrap();
        record_portable_shell_ownership(&install_root_b, &shortcut_b).unwrap();

        let path = portable_shell_ownership_path().unwrap();
        let record: PortableShellOwnership =
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(record.schema_version, PORTABLE_SHELL_OWNERSHIP_SCHEMA);
        assert_eq!(record.product, PORTABLE_SHELL_OWNERSHIP_PRODUCT);
        assert_eq!(record.install_roots.len(), 2);
        assert_eq!(record.shortcut_paths.len(), 2);
        assert!(record
            .shortcut_paths
            .iter()
            .all(|value| !value.contains("KEY") && !value.contains("SECRET")));

        match previous {
            Some(value) => std::env::set_var("LOCALAPPDATA", value),
            None => std::env::remove_var("LOCALAPPDATA"),
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_payload_extraction_copies_only_declared_app_tree() {
        let root = temp_test_dir("optimized-extract");
        let package = root.join("fixture.msix");
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();

        let file = fs::File::create(&package).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        let manifest = r#"<Package><Identity Name="OpenAI.Codex" Publisher="CN=X" Version="1.0.0.0" ProcessorArchitecture="x64"/><Applications><Application Id="App" Executable="app/ChatGPT.exe"/></Applications></Package>"#;
        zip.start_file("AppxManifest.xml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.start_file("assets/not-copied.bin", options).unwrap();
        zip.write_all(b"no").unwrap();
        zip.start_file("app/ChatGPT.exe", options).unwrap();
        zip.write_all(b"entry").unwrap();
        zip.start_file("app/resources/helper.bin", options).unwrap();
        zip.write_all(b"helper").unwrap();
        zip.start_file(
            "app/resources/cua_node/bin/node_modules/%40oai/pkg/index.js",
            options,
        )
        .unwrap();
        zip.write_all(b"").unwrap();
        zip.start_file(
            "app/resources/cua_node/bin/node_modules/%24pkg/file.js",
            options,
        )
        .unwrap();
        zip.write_all(b"").unwrap();
        zip.start_file(
            "app/resources/cua_node/bin/node_modules/classic-level/prebuilds/win32-x64%2Barm64/file.node",
            options,
        )
        .unwrap();
        zip.write_all(b"").unwrap();
        zip.finish().unwrap();

        let progress = RefCell::new(Vec::new());
        let prepared = prepare_portable_payload(
            &package,
            &work,
            &root.join("Codex"),
            None,
            Some(&|update| {
                progress.borrow_mut().push(update);
                Ok(())
            }),
        )
        .unwrap();
        assert!(prepared.payload_dir.join("ChatGPT.exe").is_file());
        assert!(prepared.payload_dir.join("resources/helper.bin").is_file());
        assert!(prepared
            .payload_dir
            .join("resources/cua_node/bin/node_modules/@oai/pkg/index.js")
            .is_file());
        assert!(prepared
            .payload_dir
            .join("resources/cua_node/bin/node_modules/$pkg/file.js")
            .is_file());
        assert!(prepared
            .payload_dir
            .join("resources/cua_node/bin/node_modules/classic-level/prebuilds/win32-x64+arm64/file.node")
            .is_file());
        assert!(!prepared.payload_dir.join("assets/not-copied.bin").exists());
        assert!(prepared.payload_dir.join("AppxManifest.xml").is_file());
        assert!(!work.join("extracted").exists());
        let progress = progress.into_inner();
        assert!(!progress.is_empty());
        assert_eq!(progress.first().unwrap().completed_bytes, 0);
        assert_eq!(progress.last().unwrap().completed_bytes, 11);
        assert_eq!(progress.last().unwrap().total_bytes, 11);
        assert_eq!(progress.last().unwrap().files_completed, 5);
        assert_eq!(
            progress.last().unwrap().stage,
            PortableInstallStage::StartupCompatibility
        );
        assert!(progress[..progress.len() - 1]
            .iter()
            .all(|update| update.stage == PortableInstallStage::Extracting));
        assert!(progress
            .windows(2)
            .all(|window| window[1].completed_bytes >= window[0].completed_bytes));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn portable_payload_mcp_paths_follow_staging_to_final_move() {
        let root = temp_test_dir("portable-mcp-staging-move");
        let package = root.join("fixture.msix");
        let work = root.join("work");
        let final_root = root.join("Codex");
        fs::create_dir_all(&work).unwrap();

        let file = fs::File::create(&package).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        let manifest = r#"<Package><Identity Name="OpenAI.Codex" Publisher="CN=X" Version="1.0.0.0" ProcessorArchitecture="x64"/><Applications><Application Id="App" Executable="app/ChatGPT.exe"/></Applications></Package>"#;
        zip.start_file("AppxManifest.xml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.start_file("app/ChatGPT.exe", options).unwrap();
        zip.write_all(b"entry").unwrap();
        zip.start_file("app/resources/cua_node/bin/node.exe", options)
            .unwrap();
        zip.write_all(&fake_pe_image(3)).unwrap();
        zip.start_file(
            "app/resources/plugins/openai-bundled/plugins/codex-app-tools/.mcp.json",
            options,
        )
        .unwrap();
        zip.write_all(
            br#"{"mcpServers":{"codex_app":{"command":"cmd.exe","args":["/d","/s","/c","call","./scripts/launch_codex_app_tools_mcp.cmd","./server.mjs"]}}}"#,
        )
        .unwrap();
        zip.start_file(
            "app/resources/plugins/openai-bundled/plugins/codex-app-tools/server.mjs",
            options,
        )
        .unwrap();
        zip.write_all(b"server").unwrap();
        zip.finish().unwrap();

        let prepared = prepare_portable_payload(&package, &work, &final_root, None, None).unwrap();
        let staging_payload = prepared.payload_dir;
        assert_ne!(staging_payload, final_root);
        fs::rename(&staging_payload, &final_root).unwrap();

        let config_path = final_root
            .join("resources")
            .join(CODEX_APP_TOOLS_MCP_CONFIG);
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
        let server = &config["mcpServers"]["codex_app"];
        let expected_node = final_root
            .join("resources")
            .join("cua_node")
            .join("bin")
            .join("node.exe");
        let expected_server = final_root
            .join("resources")
            .join(CODEX_APP_TOOLS_MCP_CONFIG)
            .parent()
            .unwrap()
            .join("server.mjs");
        assert_eq!(server["command"], expected_node.to_string_lossy().as_ref());
        assert_eq!(
            server["args"],
            serde_json::json!([expected_server.to_string_lossy().as_ref()])
        );
        assert!(expected_node.is_file());
        assert!(expected_server.is_file());

        fs::remove_dir_all(root).unwrap();
    }

    fn write_usb_overlay_fixture(package: &Path) -> Vec<u8> {
        let file = fs::File::create(package).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        let compatible = required_usb_patch_fixture(true, true);
        let compatible_asar = compatible.join("resources/app.asar");
        let asar_bytes = fake_asar_archive_with_member(&fs::read(&compatible_asar).unwrap());
        fs::write(&compatible_asar, &asar_bytes).unwrap();
        let official_entry = fake_pe_image_with_electron_asar_hash(
            &app_asar_header_sha256(&compatible_asar).unwrap(),
        );
        let manifest = r#"<Package><Identity Name="OpenAI.Codex" Publisher="CN=X" Version="1.0.0.0" ProcessorArchitecture="x64"/><Applications><Application Id="App" Executable="app/ChatGPT.exe"/></Applications></Package>"#;
        zip.start_file("AppxManifest.xml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.start_file("app/ChatGPT.exe", options).unwrap();
        zip.write_all(&official_entry).unwrap();
        zip.start_file("app/Codex.exe", options).unwrap();
        zip.write_all(b"official package alias bytes").unwrap();
        zip.start_file("app/resources/app.asar", options).unwrap();
        zip.write_all(&asar_bytes).unwrap();
        zip.start_file(format!("app/resources/{CODEX_CUA_CLIENT_BASE}"), options).unwrap();
        zip.write_all(&fs::read(compatible.join("resources").join(CODEX_CUA_CLIENT_BASE)).unwrap()).unwrap();
        zip.start_file("app/resources/rg.exe", options).unwrap();
        zip.write_all(&fake_pe_image(3)).unwrap();
        zip.finish().unwrap();
        fs::remove_dir_all(compatible).unwrap();
        official_entry
    }

    #[cfg(windows)]
    #[test]
    fn usb_staging_commits_with_multiple_readers_and_preserves_the_fast_path() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};

        let root = temp_test_dir("usb-staging-multiple-readers");
        let source = root.join("assembling");
        let ready = root.join("payload");
        fs::create_dir_all(source.join("resources/nested")).unwrap();
        fs::create_dir_all(source.join("locales/empty")).unwrap();
        fs::write(source.join("locales/example.pak"), b"movable directory").unwrap();
        fs::write(source.join("resources/rg.exe"), b"movable file").unwrap();
        let top = source.join("icudtl.dat");
        let nested = source.join("resources/nested/reader.dat");
        fs::write(&top, b"delete-sharing reader").unwrap();
        fs::write(&nested, b"reader denies deletion").unwrap();
        let shared = fs::OpenOptions::new().read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).open(&top).unwrap();
        let strict = fs::OpenOptions::new().read(true)
            .share_mode(FILE_SHARE_READ).open(&nested).unwrap();
        assert!(is_transient_windows_fs_error(&fs::rename(&source, &ready).unwrap_err()));
        assert!(fs::OpenOptions::new().write(true).open(source.join("resources/rg.exe")).is_ok());

        stage_usb_payload(&source, &ready).unwrap();
        let live = root.join("Codex");
        fs::rename(&ready, &live).unwrap();
        assert_eq!(fs::read(live.join("icudtl.dat")).unwrap(), b"delete-sharing reader");
        assert_eq!(fs::read(live.join("resources/nested/reader.dat")).unwrap(), b"reader denies deletion");
        assert_eq!(fs::read(live.join("resources/rg.exe")).unwrap(), b"movable file");
        assert!(live.join("locales/empty").is_dir());
        assert!(top.is_file() && nested.is_file());
        assert!(!source.join("locales").exists() && !source.join("resources/rg.exe").exists());
        drop((shared, strict));

        let clean = root.join("clean-payload");
        stage_usb_payload(&live, &clean).unwrap();
        assert!(!live.exists() && clean.join("icudtl.dat").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn usb_staging_unreadable_file_reports_entry_and_allows_a_fresh_retry() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = temp_test_dir("usb-staging-retry");
        let live = root.join("Codex");
        fs::create_dir(&live).unwrap();
        fs::write(live.join("old"), b"previous installation").unwrap();
        let source = root.join("assembling");
        fs::create_dir(&source).unwrap();
        let file = source.join("locked.pak");
        fs::write(&file, b"new payload").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
        let err = stage_usb_payload(&source, &root.join("failed-payload")).unwrap_err();
        assert!(err.to_string().contains("locked.pak"), "{err}");
        assert_eq!(fs::read(live.join("old")).unwrap(), b"previous installation");
        drop(held);
        let ready = root.join("fresh-payload");
        stage_usb_payload(&source, &ready).unwrap();
        assert_eq!(fs::read(ready.join("locked.pak")).unwrap(), b"new payload");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn usb_staging_does_not_publish_a_file_still_open_for_writing() {
        let root = temp_test_dir("usb-staging-active-writer");
        let source = root.join("assembling");
        fs::create_dir(&source).unwrap();
        let file = source.join("changing.dat");
        fs::write(&file, b"unfinished").unwrap();
        let held = fs::OpenOptions::new().write(true).open(&file).unwrap();
        let ready = root.join("payload");
        let error = stage_usb_payload(&source, &ready).unwrap_err();
        assert!(error.to_string().contains("changing.dat"), "{error}");
        assert!(!ready.join("changing.dat").exists());
        drop(held);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn usb_staging_completes_while_extracted_sidecar_denies_writes() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

        let root = temp_test_dir("usb-sidecar-sharing");
        let package = root.join("fixture.msix");
        let shim = root.join("CodexEntryShim.exe");
        fs::write(&shim, b"trusted test shim bytes").unwrap();
        write_usb_overlay_fixture(&package);
        let work = root.join("work");
        let sidecar = work.join("assembling/resources/rg.exe");
        let held = RefCell::new(None);
        let hold_after_extraction = |update: PortableExtractionProgress| {
            if update.stage == PortableInstallStage::StartupCompatibility {
                let file = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
                    .open(&sidecar).unwrap();
                let conflict = fs::OpenOptions::new().write(true).open(&sidecar).unwrap_err();
                assert_eq!(conflict.raw_os_error(), Some(32));
                *held.borrow_mut() = Some(file);
            }
            Ok(())
        };
        prepare_portable_payload(
            &package, &work, &root.join("Codex"), Some(&shim), Some(&hold_after_extraction),
        ).unwrap();
        let _held_until_commit = held.into_inner().unwrap();
        let installed = root.join("Codex");
        fs::rename(work.join("payload"), &installed).unwrap();
        assert_eq!(fs::read(installed.join("resources/rg.exe")).unwrap(), fake_pe_image(2));
        drop(_held_until_commit);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn usb_entry_overlay_preserves_official_entry_and_fails_closed_on_tampering() {
        let root = temp_test_dir("entry-overlay");
        let package = root.join("fixture.msix");
        let work = root.join("work");
        let shim = root.join("CodexEntryShim.exe");
        fs::write(&shim, b"trusted test shim bytes").unwrap();
        let official_entry = write_usb_overlay_fixture(&package);

        let prepared =
            prepare_portable_payload(&package, &work, &root.join("Codex"), Some(&shim), None)
                .unwrap();
        let payload = prepared.payload_dir;
        assert_eq!(
            fs::read(payload.join("CodexCore.dat")).unwrap(),
            official_entry
        );
        assert_eq!(
            fs::read(payload.join("ChatGPT.exe")).unwrap(),
            b"trusted test shim bytes"
        );
        assert_eq!(
            fs::read(payload.join("CodexAliasCore.dat")).unwrap(),
            b"official package alias bytes"
        );
        assert_eq!(
            fs::read(payload.join("Codex.exe")).unwrap(),
            b"trusted test shim bytes",
            "the package's undeclared Codex.exe alias must also route through the shim"
        );
        assert_eq!(
            installed_app_exe(&payload),
            Some(payload.join("ChatGPT.exe")),
            "the package entry remains the shim"
        );
        assert_eq!(
            installed_codex_launch_exe_for_usb_mode(&payload).unwrap(),
            payload.join("CodexCore.dat")
        );

        fs::write(payload.join("Codex.exe"), b"tampered alias").unwrap();
        assert!(installed_codex_launch_exe_for_usb_mode(&payload).is_err());
        fs::write(payload.join("Codex.exe"), b"trusted test shim bytes").unwrap();
        fs::write(payload.join("ChatGPT.exe"), b"tampered shim").unwrap();
        assert!(installed_codex_launch_exe_for_usb_mode(&payload).is_err());
        fs::write(payload.join("ChatGPT.exe"), b"trusted test shim bytes").unwrap();
        fs::write(root.join("CodexEntryShim.exe"), b"tampered trusted shim").unwrap();
        assert!(installed_codex_launch_exe_for_usb_mode(&payload).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn usb_launch_requires_overlay_but_standard_portable_launch_remains_compatible() {
        let root = temp_test_dir("entry-overlay-required");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("AppxManifest.xml"),
            r#"<Package><Applications><Application Executable="ChatGPT.exe" /></Applications></Package>"#,
        )
        .unwrap();
        fs::write(root.join("ChatGPT.exe"), b"legacy portable entry").unwrap();

        assert_eq!(
            installed_codex_launch_exe(&root).unwrap(),
            root.join("ChatGPT.exe")
        );
        assert!(installed_usb_codex_launch_exe(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_launches_preserved_pe_image_from_non_exe_extension() {
        use std::process::Command;
        let root = temp_test_dir("non-exe-launch");
        let source = std::env::current_exe().unwrap();
        let payload = root.join("CodexCore.dat");
        fs::copy(source, &payload).unwrap();
        let output = Command::new(&payload)
            .arg("--list")
            .output()
            .expect("Windows should launch an explicitly named PE image without an .exe extension");
        assert!(
            output.status.success(),
            "renamed test PE should execute; status={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a verified Codex MSIX or prepared USB payload and CodexEntryShim.exe in the CODEX_REAL_MSIX_SMOKE_* variables"]
    fn real_msix_codex_core_opens_from_portable_tree() {
        let package_or_payload = std::env::var_os("CODEX_REAL_MSIX_SMOKE_PATH")
            .map(PathBuf::from)
            .expect("CODEX_REAL_MSIX_SMOKE_PATH must name a verified Codex MSIX or prepared USB payload");
        let entry_shim = std::env::var_os("CODEX_REAL_MSIX_SMOKE_SHIM_PATH")
            .map(PathBuf::from)
            .expect("CODEX_REAL_MSIX_SMOKE_SHIM_PATH must name CodexEntryShim.exe");
        assert!(
            package_or_payload.is_file() || package_or_payload.is_dir(),
            "test MSIX or prepared payload is missing: {}",
            package_or_payload.display()
        );
        assert!(
            entry_shim.is_file(),
            "test USB entry shim is missing: {}",
            entry_shim.display()
        );

        let _env_lock = test_env_lock();
        let root = temp_test_dir("real-msix-smoke");
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        let result = (|| {
            let bundle_entry_shim = root.join("CodexEntryShim.exe");
            fs::copy(&entry_shim, &bundle_entry_shim)
                .map_err(|error| format!("copy real USB entry shim: {error}"))?;
            let (payload, version, processor_architecture) = if package_or_payload.is_dir() {
                let manifest = fs::read_to_string(package_or_payload.join("AppxManifest.xml"))
                    .map_err(|error| format!("read prepared USB payload manifest: {error}"))?;
                let identity = parse_appx_manifest_xml(&manifest)
                    .map_err(|error| format!("parse prepared USB payload manifest: {error}"))?;
                if !package_or_payload.join("CodexCore.dat").is_file() {
                    return Err("prepared USB payload has no CodexCore.dat".to_string());
                }
                (
                    package_or_payload.clone(),
                    identity.version,
                    identity.processor_architecture,
                )
            } else {
                let prepared = prepare_portable_payload(
                    &package_or_payload,
                    &work,
                    &work.join("payload"),
                    Some(&bundle_entry_shim),
                    None,
                )
                .map_err(|error| format!("extract and prepare real USB Codex MSIX: {error}"))?;
                (
                    prepared.payload_dir,
                    prepared.identity.version,
                    prepared.identity.processor_architecture,
                )
            };
            let installed = crate::InstalledWindowsCodex {
                app_version_unavailable: false,
                path: payload.to_string_lossy().into_owned(),
                version: version.clone(),
                arch: Some(processor_architecture),
                source: "portable".to_string(),
                package_family_name: None,
                package_volume: None,
                installed_at: None,
            };
            let options = crate::LaunchOptions {
                disable_codex_self_updates: true,
                environment: Vec::new(),
                usb_integrity_transaction: true,
                require_usb_entry_overlay: true,
                codex_home: Some(root.join("isolated-codex-home")),
                locale_override: Some("zh-CN".to_string()),
                portable_launch_policy: crate::PortableLaunchPolicy::UsbCompatible,
                ..crate::LaunchOptions::default()
            };
            let profile = root.join("isolated-profile");
            let appdata = profile.join("Roaming");
            let local_appdata = profile.join("Local");
            let userprofile = profile.join("User");
            fs::create_dir_all(&appdata).unwrap();
            fs::create_dir_all(&local_appdata).unwrap();
            fs::create_dir_all(&userprofile).unwrap();
            let previous_appdata = std::env::var_os("APPDATA");
            let previous_local_appdata = std::env::var_os("LOCALAPPDATA");
            let previous_userprofile = std::env::var_os("USERPROFILE");
            let previous_home = std::env::var_os("HOME");
            let previous_codex_cli_path = std::env::var_os("CODEX_CLI_PATH");
            let previous_codex_node = std::env::var_os("CODEX_NODE");
            let previous_codex_mcp_node_path = std::env::var_os("CODEX_MCP_NODE_PATH");
            std::env::set_var("APPDATA", &appdata);
            std::env::set_var("LOCALAPPDATA", &local_appdata);
            std::env::set_var("USERPROFILE", &userprofile);
            std::env::set_var("HOME", &userprofile);
            // The desktop runner sets these overrides for Codex-launched tasks.
            // They would make this packaged-payload smoke borrow the caller's
            // installed CLI/Node binaries, defeating root-scoped cleanup and
            // testing a different runtime than a USB installation uses.
            std::env::remove_var("CODEX_CLI_PATH");
            std::env::remove_var("CODEX_NODE");
            std::env::remove_var("CODEX_MCP_NODE_PATH");
            let report = crate::launch_codex_with_options(&installed, options)
                .map_err(|error| format!("real Codex core did not start: {error}"));
            restore_test_env("APPDATA", previous_appdata);
            restore_test_env("LOCALAPPDATA", previous_local_appdata);
            restore_test_env("USERPROFILE", previous_userprofile);
            restore_test_env("HOME", previous_home);
            restore_test_env("CODEX_CLI_PATH", previous_codex_cli_path);
            restore_test_env("CODEX_NODE", previous_codex_node);
            restore_test_env("CODEX_MCP_NODE_PATH", previous_codex_mcp_node_path);
            let report = report?;
            if !report.usable_window_confirmed {
                return Err(format!(
                    "real Codex core exited without a usable window: {report:?}"
                ));
            }
            println!(
                "real Codex smoke passed version={} launch_mode={} usable_window_confirmed={}",
                version, report.launch_mode, report.usable_window_confirmed
            );
            Ok(())
        })();

        let payload = if package_or_payload.is_dir() {
            package_or_payload.clone()
        } else {
            work.join("payload")
        };
        if payload.is_dir() {
            let _ = crate::windows_process::close_processes_for_root(20, &payload);
        }
        if result.is_err() && std::env::var_os("CODEX_REAL_MSIX_SMOKE_KEEP").is_some() {
            println!("real Codex smoke scratch retained at {}", root.display());
            panic!("{}", result.unwrap_err());
        }
        let cleanup = fs::remove_dir_all(&root);
        if let Err(error) = result {
            let cleanup_note = cleanup
                .err()
                .map(|cleanup_error| format!("; scratch cleanup failed: {cleanup_error}"))
                .unwrap_or_default();
            panic!("{error}{cleanup_note}");
        }
        cleanup.expect("remove isolated real Codex smoke directory");
    }

    #[cfg(windows)]
    fn restore_test_env(name: &str, value: Option<std::ffi::OsString>) {
        if let Some(value) = value {
            std::env::set_var(name, value);
        } else {
            std::env::remove_var(name);
        }
    }

    /// Release QA hook: exercises the exact USB extraction/transaction path
    /// against a real, already verified MSIX without starting Codex or writing
    /// shell metadata. It is opt-in because the package is roughly 800 MB.
    #[test]
    #[ignore = "set CODEX_TEST_REAL_MSIX and run this test explicitly"]
    fn real_usb_payload_extracts_transactionally() {
        let package = std::env::var_os("CODEX_TEST_REAL_MSIX")
            .map(PathBuf::from)
            .expect("CODEX_TEST_REAL_MSIX must name the verified real MSIX");
        assert!(package.is_file(), "{}", package.display());
        let root = temp_test_dir("real-usb-msix");
        let install_root = root.join("apps/Codex");
        let mut boundaries = Vec::new();
        let report = install_portable_from_msix_with_observer_options(
            &package,
            &install_root,
            PortableInstallOptions::usb_offline(),
            &mut |boundary| {
                boundaries.push(boundary);
                Ok(())
            },
        )
        .unwrap();

        assert!(report.success);
        assert!(!report.relaunched);
        assert!(!report.shortcut_created);
        assert!(!report.uninstall_entry_created);
        assert!(installed_app_exe(&install_root).is_some());
        assert!(install_root.join("AppxManifest.xml").is_file());
        assert!(boundaries
            .iter()
            .any(|boundary| matches!(boundary, PortableBoundary::AfterMoveNew { .. })));
        assert!(!root.join("apps/.codex-app-manager-staging").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn portable_directory_rename_retries_transient_windows_lock_errors() {
        let attempts = Cell::new(0usize);
        let sleeps = RefCell::new(Vec::new());

        rename_with_retry(
            "test rename",
            Path::new("source"),
            Path::new("destination"),
            || {
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                if attempt < 3 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok(())
                }
            },
            |duration| sleeps.borrow_mut().push(duration),
        )
        .unwrap();

        assert_eq!(attempts.get(), 3);
        assert_eq!(
            sleeps.into_inner(),
            vec![Duration::from_millis(50), Duration::from_millis(100)]
        );
    }

    #[test]
    fn portable_directory_rename_recognizes_all_transient_windows_codes() {
        for code in [5, 32, 33] {
            assert!(is_transient_windows_fs_error(
                &io::Error::from_raw_os_error(code)
            ));
        }
        assert!(!is_transient_windows_fs_error(
            &io::Error::from_raw_os_error(2)
        ));
    }

    #[test]
    fn portable_directory_rename_does_not_retry_permanent_errors() {
        let attempts = Cell::new(0usize);
        let sleeps = Cell::new(0usize);

        let err = rename_with_retry(
            "test rename",
            Path::new("source"),
            Path::new("destination"),
            || {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from_raw_os_error(2))
            },
            |_| sleeps.set(sleeps.get() + 1),
        )
        .unwrap_err();

        assert_eq!(err.raw_os_error(), Some(2));
        assert_eq!(attempts.get(), 1);
        assert_eq!(sleeps.get(), 0);
    }

    #[test]
    fn portable_directory_rename_retry_is_bounded() {
        let attempts = Cell::new(0usize);
        let sleeps = Cell::new(0usize);

        let err = rename_with_retry(
            "test rename",
            Path::new("source"),
            Path::new("destination"),
            || {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from_raw_os_error(5))
            },
            |_| sleeps.set(sleeps.get() + 1),
        )
        .unwrap_err();

        assert_eq!(err.raw_os_error(), Some(5));
        assert_eq!(attempts.get(), WINDOWS_FS_RETRY_DELAYS_MS.len() + 1);
        assert_eq!(sleeps.get(), WINDOWS_FS_RETRY_DELAYS_MS.len());
    }

    #[test]
    fn uninstall_sharing_violation_recovers_after_install_root_process_close() {
        let released = Cell::new(false);
        let recoveries = Cell::new(0usize);
        let attempts = Cell::new(0usize);
        let sleeps = Cell::new(0usize);
        sharing_violation_retry(
            || {
                attempts.set(attempts.get() + 1);
                if released.get() {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(32))
                }
            },
            || {
                recoveries.set(recoveries.get() + 1);
                released.set(true);
                Ok(())
            },
            |_| sleeps.set(sleeps.get() + 1),
        )
        .expect("retry after root-scoped Codex close should complete");
        assert_eq!(recoveries.get(), 1);
        assert_eq!(attempts.get(), 2);
        assert_eq!(sleeps.get(), 1);
    }

    #[test]
    fn uninstall_sharing_violation_retries_locks_that_outlive_original_window() {
        let attempts = Cell::new(0usize);
        let recoveries = Cell::new(0usize);
        let sleeps = Cell::new(0usize);
        sharing_violation_retry(
            || {
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                if attempt <= 10 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok(())
                }
            },
            || {
                recoveries.set(recoveries.get() + 1);
                Ok(())
            },
            |_| sleeps.set(sleeps.get() + 1),
        )
        .expect("temporary lock should clear within the extended bounded window");

        assert_eq!(attempts.get(), 11);
        assert_eq!(recoveries.get(), 1);
        assert_eq!(sleeps.get(), 10);
    }

    #[cfg(windows)]
    #[test]
    fn uninstall_removes_install_after_a_real_file_lock_outlives_old_retry_window() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = temp_test_dir("uninstall-delayed-file-lock");
        fs::create_dir_all(&root).unwrap();
        let locked_file_path = root.join("locked-payload.bin");
        fs::write(&locked_file_path, b"temporary lock fixture").unwrap();
        let locked_file = fs::OpenOptions::new()
            .read(true)
            // FILE_SHARE_READ | FILE_SHARE_WRITE, deliberately omitting
            // FILE_SHARE_DELETE so remove_dir_all receives ERROR_SHARING_VIOLATION.
            .share_mode(0x0000_0003)
            .open(&locked_file_path)
            .unwrap();
        let release_thread = thread::spawn(move || {
            thread::sleep(Duration::from_secs(12));
            drop(locked_file);
        });

        let result = remove_install_path_with_process_recovery(&root);
        release_thread.join().unwrap();
        assert!(result.expect("removal should retry until the file handle is released"));
        assert!(!root.exists());
    }

    #[test]
    fn uninstall_sharing_violation_has_a_finite_budget_and_surfaces_failure() {
        let recoveries = Cell::new(0usize);
        let attempts = Cell::new(0usize);
        let sleeps = Cell::new(0usize);
        let error = sharing_violation_retry(
            || {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from_raw_os_error(32))
            },
            || {
                recoveries.set(recoveries.get() + 1);
                Ok(())
            },
            |_| sleeps.set(sleeps.get() + 1),
        )
        .expect_err("exhausted lock retries must be reported");
        assert_eq!(error.raw_os_error(), Some(32));
        assert_eq!(recoveries.get(), 1);
        assert_eq!(attempts.get(), WINDOWS_UNINSTALL_RETRY_DELAYS_MS.len() + 1);
        assert_eq!(sleeps.get(), WINDOWS_UNINSTALL_RETRY_DELAYS_MS.len());
    }

    #[test]
    fn uninstall_access_and_lock_errors_retry_without_process_recovery() {
        for code in [5, 33] {
            let attempts = Cell::new(0usize);
            let recoveries = Cell::new(0usize);
            let sleeps = Cell::new(0usize);
            sharing_violation_retry(
                || {
                    let attempt = attempts.get() + 1;
                    attempts.set(attempt);
                    if attempt == 1 {
                        Err(io::Error::from_raw_os_error(code))
                    } else {
                        Ok(())
                    }
                },
                || {
                    recoveries.set(recoveries.get() + 1);
                    Ok(())
                },
                |_| sleeps.set(sleeps.get() + 1),
            )
            .expect("transient access/lock error should retry once");
            assert_eq!(attempts.get(), 2, "raw error {code}");
            assert_eq!(sleeps.get(), 1, "raw error {code}");
            assert_eq!(recoveries.get(), 0, "raw error {code}");
        }
    }

    #[test]
    fn uninstall_access_and_lock_errors_have_a_finite_budget() {
        for code in [5, 33] {
            let attempts = Cell::new(0usize);
            let recoveries = Cell::new(0usize);
            let sleeps = Cell::new(0usize);
            let error = sharing_violation_retry(
                || {
                    attempts.set(attempts.get() + 1);
                    Err(io::Error::from_raw_os_error(code))
                },
                || {
                    recoveries.set(recoveries.get() + 1);
                    Ok(())
                },
                |_| sleeps.set(sleeps.get() + 1),
            )
            .expect_err("retry exhaustion must surface the OS error");
            assert_eq!(error.raw_os_error(), Some(code));
            assert_eq!(attempts.get(), WINDOWS_UNINSTALL_RETRY_DELAYS_MS.len() + 1);
            assert_eq!(sleeps.get(), WINDOWS_UNINSTALL_RETRY_DELAYS_MS.len());
            assert_eq!(recoveries.get(), 0, "raw error {code}");
        }
    }

    /// When the AppX data container cannot be enumerated, purge fails — this
    /// must stay non-fatal so the portable uninstall can still report partial
    /// success and offer a retry.
    #[test]
    fn user_data_purge_failure_is_non_fatal_in_metadata_cleanup() {
        let _env_lock = test_env_lock();
        let home = temp_test_dir("purge-home");
        // A regular file at `Packages` makes the known AppX data enumeration
        // fail. A regular file at `.codex` itself is a valid removable data
        // target and is intentionally deleted by the production cleanup.
        let local_app_data = home.join("LocalAppData");
        fs::create_dir_all(&local_app_data).unwrap();
        fs::write(local_app_data.join("Packages"), b"not-a-directory").unwrap();
        let prev_user = std::env::var_os("USERPROFILE");
        let prev_home = std::env::var_os("HOME");
        let prev_local = std::env::var_os("LOCALAPPDATA");
        let prev_appdata = std::env::var_os("APPDATA");
        // SAFETY: test-only, serialised by the unique temp dir; restored below.
        std::env::set_var("USERPROFILE", &home);
        std::env::set_var("HOME", &home);
        std::env::set_var("LOCALAPPDATA", home.join("LocalAppData"));
        std::env::set_var("APPDATA", home.join("AppData"));
        let report = cleanup_portable_metadata(true).expect("purge failure must not Err");
        match prev_user {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_local {
            Some(v) => std::env::set_var("LOCALAPPDATA", v),
            None => std::env::remove_var("LOCALAPPDATA"),
        }
        match prev_appdata {
            Some(v) => std::env::set_var("APPDATA", v),
            None => std::env::remove_var("APPDATA"),
        }
        assert!(report.success);
        assert!(report.partial, "purge IO failure should mark partial");
        assert!(!report.purged_user_data);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("User data cleanup failed")));
        let _ = fs::remove_dir_all(home);
    }

    #[cfg(windows)]
    #[test]
    fn locked_profile_purge_reports_failure_then_succeeds_after_release() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = temp_test_dir("locked-profile-purge");
        let profile = root.join("usb-codex-home");
        fs::create_dir(&profile).unwrap();
        let data = profile.join("logs.sqlite");
        fs::write(&data, b"fixture").unwrap();
        let handle = fs::OpenOptions::new().read(true).share_mode(1).open(&data).unwrap();
        let error = remove_user_data_path(&profile, None).unwrap_err().to_string();
        assert!(error.contains(&profile.display().to_string()));
        assert!(data.is_file());
        drop(handle);
        assert!(remove_user_data_path(&profile, None).unwrap());
        assert!(!remove_user_data_path(&profile, None).unwrap());
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn user_data_purge_removes_known_profile_and_appx_paths_without_broad_wipe() {
        let _env_lock = test_env_lock();
        let home = temp_test_dir("purge-all");
        let local = home.join("LocalAppData");
        let roaming = home.join("AppData");
        let package = local.join("Packages").join("OpenAI.Codex_2p2nqsd0c76g0");
        let unrelated_package = local.join("Packages").join("OpenAI.Codex_otherpublisher");
        let local_openai = local.join("OpenAI").join("Codex");
        let local_logs = local.join("Codex").join("Logs");
        let roaming_openai = roaming.join("OpenAI").join("Codex");
        let roaming_codex = roaming.join("Codex");
        let installed_skills = home.join(".agents").join("skills");
        let recovery_evidence = local
            .join("CodexAppxDataBackups")
            .join("OpenAI.Codex_2p2nqsd0c76g0");
        for path in [
            home.join(".codex"),
            package.clone(),
            unrelated_package.clone(),
            local_openai.clone(),
            local_logs.clone(),
            roaming_openai.clone(),
            roaming_codex.clone(),
            installed_skills.clone(),
            recovery_evidence.clone(),
        ] {
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("marker.txt"), b"codex test data").unwrap();
        }
        fs::write(
            local.join("Codex").join("keep.txt"),
            b"unrelated local data",
        )
        .unwrap();

        let previous = [
            ("USERPROFILE", std::env::var_os("USERPROFILE")),
            ("HOME", std::env::var_os("HOME")),
            ("LOCALAPPDATA", std::env::var_os("LOCALAPPDATA")),
            ("APPDATA", std::env::var_os("APPDATA")),
        ];
        std::env::set_var("USERPROFILE", &home);
        std::env::set_var("HOME", &home);
        std::env::set_var("LOCALAPPDATA", &local);
        std::env::set_var("APPDATA", &roaming);

        let mut notes = Vec::new();
        let purged = purge_codex_user_data(&mut notes).expect("known data paths should purge");

        for (name, value) in previous {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }

        assert!(purged);
        for path in [
            home.join(".codex"),
            installed_skills,
            package,
            local_openai,
            local_logs,
            roaming_openai,
            roaming_codex,
        ] {
            assert!(!path.exists(), "purge left known path: {}", path.display());
        }
        assert!(
            unrelated_package.exists(),
            "purge removed an unrelated package"
        );
        assert!(local.join("Codex").join("keep.txt").exists());
        assert!(
            recovery_evidence.exists(),
            "the primary purge deleted AppX recovery evidence before system cleanup"
        );
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn cleanup_boundary_rejects_relative_and_parent_traversal() {
        assert!(validate_cleanup_path(Path::new("relative/.codex")).is_err());
        let root = canonical_temp_dir().join("codex-cleanup-boundary-missing");
        assert!(validate_cleanup_path(&root.join("child")).is_ok());
        assert!(validate_cleanup_path(&root.join("..").join("escape")).is_err());
    }

    #[test]
    fn unknown_portable_metadata_is_explicitly_preserved() {
        let report = metadata_cleanup_result("preserved", "other-user-shortcut").unwrap();
        assert!(!report.0);
        assert!(report.1.unwrap().contains("ownership"));
        assert!(metadata_cleanup_result("query-failed", "entry").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn portable_registry_collision_is_not_manager_ownership() {
        let script = format!(
            r#"{}
function Get-ItemProperty {{ [pscustomobject]@{{ InstallLocation='C:\OtherUserApp'; DisplayName='Codex'; Publisher='OpenAI'; UninstallString='uninstall.exe' }} }}
if ($null -eq (Get-OwnedPortableEntry)) {{ 'preserved' }} else {{ 'wrongly-owned' }}
"#,
            portable_metadata_ownership_script()
        );
        assert_eq!(run_powershell(&script).unwrap().trim(), "preserved");
        let script = format!(
            r#"{}
function Get-ItemProperty {{ [pscustomobject]@{{ InstallLocation='C:\OwnedCodex'; CodexAppManagerProduct='codex-app-manager' }} }}
if ($null -ne (Get-OwnedPortableEntry)) {{ 'owned' }} else {{ 'missing' }}
"#,
            portable_metadata_ownership_script()
        );
        assert_eq!(run_powershell(&script).unwrap().trim(), "owned");
    }

    #[cfg(windows)]
    #[test]
    fn portable_shell_cleanup_script_covers_legacy_locations_and_names() {
        let script = portable_metadata_ownership_script();
        for needle in [
            "ChatGPT.lnk",
            "CCSwitch.lnk",
            "Codex Switch.lnk",
            "$env:PUBLIC",
            "portable-shell-ownership.json",
            "codex-app-manager:managed-portable",
        ] {
            assert!(
                script.contains(needle),
                "script lost required token: {needle}"
            );
        }
        let parsed = format!("{script}\n'parsed'");
        assert_eq!(run_powershell(&parsed).unwrap().trim(), "parsed");
    }

    #[test]
    fn usb_shortcut_repair_targets_shim_without_creating_or_deleting_links() {
        let root = Path::new("E:/usb-current/apps/Codex");
        let shim = root.join("ChatGPT.exe");
        let script = repair_owned_usb_shortcuts_script(root, &shim);
        assert!(script.contains(&format!(
            "$link.TargetPath = {}",
            ps_quote(&shim.to_string_lossy())
        )));
        assert!(script.contains("Test-OwnedUsbShortcutForRepair $shortcutPath $link $record"));
        assert!(script.contains("Test-Path -LiteralPath $shortcutPath -PathType Leaf"));
        assert!(script.contains(&format!(
            "$target -ine {}",
            ps_quote(&root.join(USB_ENTRY_ORIGINAL_EXE).to_string_lossy())
        )));
        assert!(!script
            .split("$record = Get-PortableShellOwnership")
            .last()
            .unwrap()
            .contains("Remove-Item"));
        assert!(!script.contains("$link.Arguments ="));
        assert!(!script.contains(&format!(
            "$link.TargetPath = {}",
            ps_quote(&root.join(USB_ENTRY_ORIGINAL_EXE).to_string_lossy())
        )));
        #[cfg(windows)]
        assert_powershell_parses(&script);
    }

    #[cfg(windows)]
    #[test]
    fn usb_shortcut_repair_requires_positive_provenance_and_exact_legacy_target() {
        let script = format!(
            r#"{ownership}
{policy}
$path = 'C:\Users\Fixture\Desktop\ChatGPT.lnk'
$link = [pscustomobject]@{{ TargetPath='E:\usb-oneclick-v0.5.24-20261023-model-host-tools-fix-r4\apps\Codex\CodexCore.dat'; Description='codex-app-manager:managed-portable'; Arguments='' }}
if (-not (Test-OwnedUsbShortcutForRepair $path $link $null)) {{ throw 'owned old Core.dat was not repairable' }}
$link.Description = ''
if (Test-OwnedUsbShortcutForRepair $path $link $null) {{ throw 'unknown ownership must survive' }}
$record = [pscustomobject]@{{ shortcutPaths=@($path); installRoots=@('E:\usb-oneclick-v0.5.24-20261023-model-host-tools-fix-r4\apps\Codex') }}
if (-not (Test-OwnedUsbShortcutForRepair $path $link $record)) {{ throw 'recorded ownership was not repairable' }}
if (Test-OwnedUsbShortcutForRepair 'C:\Users\Fixture\Desktop\User.lnk' $link $record) {{ throw 'root alone is not ownership' }}
$link.Description = 'codex-app-manager:managed-portable'
$link.TargetPath = 'C:\Program Files\WindowsApps\Official\ChatGPT.exe'
if (Test-OwnedUsbShortcutForRepair $path $link $record) {{ throw 'official app must survive' }}
$link.TargetPath = 'E:\usb-old\apps\Codex\ChatGPT.exe'
$link.Arguments = '--user-custom-option'
if (Test-OwnedUsbShortcutForRepair $path $link $record) {{ throw 'custom arguments must survive' }}
'passed'
"#,
            ownership = portable_metadata_ownership_script(),
            policy = usb_shortcut_repair_policy_script(),
        );
        assert_eq!(run_powershell(&script).unwrap().trim(), "passed");
    }

    #[cfg(windows)]
    #[test]
    fn portable_shell_create_and_apps_features_scripts_parse() {
        let install_root = Path::new(r"C:\CodexUsb\apps\Codex");
        let shortcut = Path::new(
            r"C:\Users\Fixture\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Codex.lnk",
        );
        let exe = install_root.join("ChatGPT.exe");
        let create = create_start_menu_shortcut_script(install_root, shortcut, &exe);
        assert!(create.contains("SetAccessRule"));
        assert!(create.contains("FullControl"));
        assert_powershell_parses(&create);

        let uninstall = portable_uninstall_script(install_root);
        for needle in [
            "ChatGPT.lnk",
            "$env:PUBLIC",
            "portable-shell-ownership.json",
        ] {
            assert!(
                uninstall.contains(needle),
                "missing uninstall token: {needle}"
            );
        }
        assert_powershell_parses(&uninstall);

        let stale = portable_stale_shortcut_script();
        assert!(stale.contains("Test-PortableShortcutOwned"));
        assert!(stale.contains("Test-Path -LiteralPath $target"));
        assert_powershell_parses(&stale);
    }

    #[test]
    fn cleanup_boundary_does_not_follow_linked_ancestor() {
        let root = temp_test_dir("purge-link");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"outside must survive").unwrap();
        let link = root.join("link");
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_dir(&outside, &link);
        #[cfg(not(windows))]
        let created = std::os::unix::fs::symlink(&outside, &link);
        if let Err(error) = created {
            #[cfg(windows)]
            if error.raw_os_error() == Some(1314) {
                fs::remove_dir_all(&root).unwrap();
                return;
            }
            panic!("create test link: {error}");
        }
        assert!(validate_cleanup_path(&link.join("missing-child")).is_err());
        assert!(remove_user_data_path(&link, None).is_err());
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"outside must survive"
        );
        #[cfg(windows)]
        fs::remove_dir(link).unwrap();
        #[cfg(not(windows))]
        fs::remove_file(link).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    fn write_fake_msix(path: &Path) {
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        zip.start_file("AppxManifest.xml", opts).unwrap();
        zip.write_all(
            br#"<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10">
  <Identity Name="OpenAI.Codex" Publisher="CN=OpenAI OpCo, LLC" Version="26.602.3474.0" ProcessorArchitecture="x64" />
</Package>"#,
        )
        .unwrap();
        zip.start_file("VFS/ProgramFilesX64/Codex/Codex.exe", opts)
            .unwrap();
        zip.write_all(b"fake exe").unwrap();
        zip.start_file("VFS/ProgramFilesX64/Codex/resources/app.asar", opts)
            .unwrap();
        zip.write_all(b"fake asar").unwrap();
        zip.finish().unwrap();
    }

    fn write_fake_rebranded_msix(path: &Path) {
        // Post-rebrand layout: manifest entry is app/ChatGPT.exe while a legacy
        // Codex.exe still ships next to it (as on the real 26.707.x package).
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        zip.start_file("AppxManifest.xml", opts).unwrap();
        zip.write_all(
            br#"<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10">
  <Identity Name="OpenAI.Codex" Publisher="CN=OpenAI OpCo, LLC" Version="26.707.3748.0" ProcessorArchitecture="x64" />
  <Applications>
    <Application Id="App" Executable="app/ChatGPT.exe" EntryPoint="Windows.FullTrustApplication" />
  </Applications>
</Package>"#,
        )
        .unwrap();
        zip.start_file("app/ChatGPT.exe", opts).unwrap();
        zip.write_all(b"fake entry exe").unwrap();
        zip.start_file("app/Codex.exe", opts).unwrap();
        zip.write_all(b"legacy compat exe").unwrap();
        zip.start_file("app/resources/app.asar", opts).unwrap();
        zip.write_all(b"fake asar").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn installs_portable_payload_from_msix_layout() {
        let root = canonical_temp_dir().join(format!("codex-portable-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("Codex");
        write_fake_msix(&msix);

        let report = install_portable_from_msix_inner(&msix, &install_root, false, false).unwrap();
        assert!(report.success);
        assert!(install_root.join("Codex.exe").exists());
        assert!(install_root.join("resources/app.asar").exists());
        assert!(install_root.join("AppxManifest.xml").exists());
        assert_eq!(report.version, "26.602.3474.0");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn installs_rebranded_portable_payload_by_manifest_entry() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-rebrand-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("Codex");
        write_fake_rebranded_msix(&msix);

        let report = install_portable_from_msix_inner(&msix, &install_root, false, false).unwrap();
        assert!(report.success);
        // Payload root is the manifest entry's directory; both exes ride along.
        assert!(install_root.join("ChatGPT.exe").exists());
        assert!(install_root.join("Codex.exe").exists());
        assert!(install_root.join("resources/app.asar").exists());
        assert_eq!(report.version, "26.707.3748.0");
        // The entry executable resolves to ChatGPT.exe, not the legacy binary.
        assert_eq!(
            installed_app_exe(&install_root),
            Some(install_root.join("ChatGPT.exe"))
        );
        assert_eq!(
            report.executable_path.as_deref(),
            Some(install_root.join("ChatGPT.exe").to_string_lossy().as_ref())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn installed_app_exe_prefers_manifest_then_known_names() {
        let root =
            canonical_temp_dir().join(format!("codex-portable-exe-probe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // No manifest, legacy layout → Codex.exe via known-name probe.
        fs::write(root.join("Codex.exe"), b"legacy").unwrap();
        assert_eq!(installed_app_exe(&root), Some(root.join("Codex.exe")));

        // Both names present without a manifest → the newer entry name wins.
        fs::write(root.join("ChatGPT.exe"), b"entry").unwrap();
        assert_eq!(installed_app_exe(&root), Some(root.join("ChatGPT.exe")));

        // A manifest declaring the legacy entry overrides the probe order.
        fs::write(
            root.join("AppxManifest.xml"),
            br#"<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10">
  <Identity Name="OpenAI.Codex" Publisher="CN=X" Version="1.0.0.0" ProcessorArchitecture="x64" />
  <Applications><Application Id="App" Executable="app\Codex.exe" /></Applications>
</Package>"#,
        )
        .unwrap();
        assert_eq!(installed_app_exe(&root), Some(root.join("Codex.exe")));

        // A declared-but-missing entry means the install is broken: never
        // silently fall back to a leftover binary that happens to exist.
        fs::write(
            root.join("AppxManifest.xml"),
            br#"<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10">
  <Identity Name="OpenAI.Codex" Publisher="CN=X" Version="1.0.0.0" ProcessorArchitecture="x64" />
  <Applications><Application Id="App" Executable="app\Gone.exe" /></Applications>
</Package>"#,
        )
        .unwrap();
        assert_eq!(installed_app_exe(&root), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_fails_when_declared_entry_is_missing_from_payload() {
        // Manifest declares app/ChatGPT.exe but the payload only carries the
        // legacy app/Codex.exe (e.g. the entry was quarantined). Selecting the
        // leftover binary would health-check the wrong thing — must error out.
        let root = canonical_temp_dir().join(format!(
            "codex-portable-missing-entry-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        {
            let file = fs::File::create(&msix).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            zip.start_file("AppxManifest.xml", opts).unwrap();
            zip.write_all(
                br#"<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10">
  <Identity Name="OpenAI.Codex" Publisher="CN=OpenAI OpCo, LLC" Version="26.707.3748.0" ProcessorArchitecture="x64" />
  <Applications>
    <Application Id="App" Executable="app/ChatGPT.exe" EntryPoint="Windows.FullTrustApplication" />
  </Applications>
</Package>"#,
            )
            .unwrap();
            zip.start_file("app/Codex.exe", opts).unwrap();
            zip.write_all(b"legacy only").unwrap();
            zip.finish().unwrap();
        }

        let install_root = root.join("Codex");
        let err = install_portable_from_msix_inner(&msix, &install_root, false, false).unwrap_err();
        assert!(
            err.to_string().contains("missing from the payload"),
            "unexpected error: {err}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn replaces_existing_portable_and_removes_rollback_backup() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-replace-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("Codex");
        write_fake_msix(&msix);

        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("Codex.exe"), b"old exe").unwrap();
        fs::write(install_root.join("old-marker.txt"), b"old").unwrap();

        let report = install_portable_from_msix_inner(&msix, &install_root, false, false).unwrap();
        assert!(report.success);
        assert!(report.backup_path.is_none());
        assert!(!fs::read_dir(&root).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("Codex.rollback")));
        assert!(!install_root.join("old-marker.txt").exists());
        assert!(install_root.join("resources/app.asar").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn health_check_detects_immediate_exit_entry() {
        // whoami.exe exits instantly — models a broken payload that CreateProcess
        // accepts then immediately dies. The health check must fail closed.
        let root =
            canonical_temp_dir().join(format!("codex-portable-liveness-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let windir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
        let whoami = PathBuf::from(windir).join("System32").join("whoami.exe");
        if !whoami.is_file() {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        fs::copy(&whoami, root.join("ChatGPT.exe")).unwrap();
        fs::write(
            root.join("AppxManifest.xml"),
            br#"<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10">
  <Identity Name="OpenAI.Codex" Publisher="CN=X" Version="1.0.0.0" ProcessorArchitecture="x64" />
  <Applications><Application Id="App" Executable="app\ChatGPT.exe" /></Applications>
</Package>"#,
        )
        .unwrap();

        let err = health_check_portable_install(&root, true, true, false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("exited immediately"),
            "unexpected error: {msg}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_previous_install_removes_failed_payload() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-rollback-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let install_root = root.join("Codex");
        let backup = root.join("Codex.rollback-test");

        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("old-marker.txt"), b"old").unwrap();
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("new-marker.txt"), b"new").unwrap();

        restore_previous_install(&install_root, &backup, true).unwrap();
        assert!(install_root.join("old-marker.txt").exists());
        assert!(!install_root.join("new-marker.txt").exists());
        assert!(!backup.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fault_after_move_old_leaves_crash_window_for_recovery() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-fault-after-old-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("Codex");
        write_fake_msix(&msix);
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("old-marker.txt"), b"old").unwrap();

        inject_portable_fault(Some(PortableFault::AfterMoveOld));
        let err = install_portable_from_msix_inner(&msix, &install_root, false, false).unwrap_err();
        assert!(err.to_string().contains("after-move-old"));
        // Crash window: install missing, rollback backup present, staging payload present.
        assert!(!install_root.exists());
        let backup = fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("Codex.rollback-"))
            });
        assert!(backup.is_some(), "rollback backup must remain");
        assert!(backup.unwrap().join("old-marker.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fault_before_move_old_leaves_install_intact() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-fault-before-old-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("Codex");
        write_fake_msix(&msix);
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("old-marker.txt"), b"old").unwrap();

        inject_portable_fault(Some(PortableFault::BeforeMoveOld));
        let err = install_portable_from_msix_inner(&msix, &install_root, false, false).unwrap_err();
        assert!(err.to_string().contains("before-move-old"));
        assert!(install_root.join("old-marker.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn observer_failure_before_move_old_preserves_previous_install() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-precommit-rollback-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("apps/Codex");
        write_fake_msix(&msix);
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("old-marker.txt"), b"old").unwrap();

        let err = install_portable_from_msix_with_observer(
            &msix,
            &install_root,
            false,
            false,
            &mut |boundary| {
                if matches!(boundary, PortableBoundary::BeforeMoveOld { .. }) {
                    Err(EngineError::Install(
                        "USB bundle precommit rejected".to_string(),
                    ))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("USB bundle precommit rejected"));
        assert!(install_root.join("old-marker.txt").exists());
        assert!(!root.join("apps/.codex-app-manager-staging").exists());
        assert!(!fs::read_dir(root.join("apps"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("Codex.rollback-")
            }));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn observer_sees_rename_boundaries() {
        let root =
            canonical_temp_dir().join(format!("codex-portable-observer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("Codex");
        write_fake_msix(&msix);
        let mut kinds = Vec::new();
        install_portable_from_msix_with_observer(&msix, &install_root, false, false, &mut |b| {
            kinds.push(match b {
                PortableBoundary::BeforePrepare {
                    payload, backup, ..
                } => {
                    assert!(
                        !payload.parent().unwrap().exists(),
                        "journal event must precede all extraction writes"
                    );
                    assert!(!backup.exists());
                    "before-prepare"
                }
                PortableBoundary::BeforeMoveOld { .. } => "before-old",
                PortableBoundary::AfterMoveOld { .. } => "after-old",
                PortableBoundary::BeforeMoveNew { .. } => "before-new",
                PortableBoundary::AfterMoveNew { .. } => "after-new",
                PortableBoundary::BeforeRollback { .. } => "before-rollback",
                PortableBoundary::RollbackCompleted { .. } => "rollback-completed",
            });
            Ok(())
        })
        .unwrap();
        assert_eq!(
            kinds,
            [
                "before-prepare",
                "before-old",
                "after-old",
                "before-new",
                "after-new"
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn successful_fresh_install_rollback_emits_absent_state_evidence() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-fresh-rollback-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let msix = root.join("codex.msix");
        let install_root = root.join("Codex");
        write_fake_msix(&msix);
        let mut kinds = Vec::new();

        inject_portable_fault(Some(PortableFault::AfterMoveNew));
        let err = install_portable_from_msix_with_observer(
            &msix,
            &install_root,
            false,
            false,
            &mut |boundary| {
                kinds.push(match boundary {
                    PortableBoundary::BeforePrepare { .. } => "before-prepare",
                    PortableBoundary::BeforeMoveOld { .. } => "before-old",
                    PortableBoundary::AfterMoveOld { .. } => "after-old",
                    PortableBoundary::BeforeMoveNew { .. } => "before-new",
                    PortableBoundary::AfterMoveNew { .. } => "after-new",
                    PortableBoundary::BeforeRollback { .. } => "before-rollback",
                    PortableBoundary::RollbackCompleted { .. } => "rollback-completed",
                });
                Ok(())
            },
        )
        .unwrap_err();

        assert!(err.to_string().contains("absent state was restored"));
        assert_eq!(
            kinds,
            [
                "before-prepare",
                "before-old",
                "after-old",
                "before-new",
                "after-new",
                "before-rollback",
                "rollback-completed"
            ]
        );
        assert!(
            !install_root.exists(),
            "a fully rolled-back fresh install must be absent and safe to retry"
        );
        assert!(
            !fs::read_dir(&root).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("Codex.rollback-")),
            "a fresh rollback must not leave rollback material"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_upgrade_backup_never_reports_rollback_completion() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-missing-rollback-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let install_root = root.join("Codex");
        let backup = root.join("Codex.rollback-missing");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("new-marker.txt"), b"new").unwrap();
        let mut boundaries = Vec::new();

        let err = rollback_install_error(
            &install_root,
            &backup,
            true,
            &mut |boundary| {
                boundaries.push(boundary);
                Ok(())
            },
            portable_fault_err("after-move-new"),
        );

        assert!(err.to_string().contains("rollback backup is missing"));
        assert_eq!(boundaries.len(), 1);
        assert!(matches!(
            boundaries[0],
            PortableBoundary::BeforeRollback {
                had_previous: true,
                ..
            }
        ));
        assert!(
            !boundaries
                .iter()
                .any(|boundary| matches!(boundary, PortableBoundary::RollbackCompleted { .. })),
            "failed rollback must not emit completion evidence"
        );
        assert!(
            install_root.join("new-marker.txt").exists(),
            "failed rollback must preserve the current tree for recovery"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn successful_upgrade_rollback_restores_old_tree_before_evidence() {
        let root = canonical_temp_dir().join(format!(
            "codex-portable-upgrade-rollback-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let install_root = root.join("Codex");
        let backup = root.join("Codex.rollback-old");
        fs::create_dir_all(&install_root).unwrap();
        fs::write(install_root.join("new-marker.txt"), b"new").unwrap();
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("old-marker.txt"), b"old").unwrap();
        let mut boundaries = Vec::new();
        let mut saw_restored_tree = false;

        let err = rollback_install_error(
            &install_root,
            &backup,
            true,
            &mut |boundary| {
                match boundary {
                    PortableBoundary::BeforeRollback {
                        had_previous: true, ..
                    } => {
                        boundaries.push("before-rollback");
                        assert!(install_root.join("new-marker.txt").exists());
                        assert!(backup.join("old-marker.txt").exists());
                    }
                    PortableBoundary::RollbackCompleted {
                        had_previous: true, ..
                    } => {
                        boundaries.push("rollback-completed");
                        saw_restored_tree = install_root.join("old-marker.txt").exists()
                            && !install_root.join("new-marker.txt").exists();
                    }
                    other => panic!("unexpected rollback boundary: {other:?}"),
                }
                Ok(())
            },
            portable_fault_err("after-move-new"),
        );

        assert!(err.to_string().contains("previous install was restored"));
        assert_eq!(boundaries, ["before-rollback", "rollback-completed"]);
        assert!(
            saw_restored_tree,
            "evidence must follow the completed restore"
        );
        assert!(!backup.exists());

        let _ = fs::remove_dir_all(&root);
    }
}
