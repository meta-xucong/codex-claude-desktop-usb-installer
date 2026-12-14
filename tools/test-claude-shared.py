"""Windows regression for joint setup. Pass the bundled claude.exe for the native checks."""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
PACK = ROOT / "installer-pack"
spec = importlib.util.spec_from_file_location("shared", ROOT / "src-tauri/src/app/claude_shared.py")
shared = importlib.util.module_from_spec(spec)
spec.loader.exec_module(shared)
CLI = Path(sys.argv.pop(1)).resolve() if len(sys.argv) > 1 else None


class JointSetup(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=ROOT / "tmp")
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.user = self.base / "user"
        self.claude = self.user / ".claude"
        self.home = self.base / "usb codex"
        self.kit = self.home / "codex-agent-kit"
        self.state = self.base / "manager/shared"
        self.state.mkdir(parents=True)
        self.source = self.user / ".agents/skills"
        shutil.copytree(PACK / "skills", self.source, ignore=shutil.ignore_patterns("__pycache__"))
        shutil.copytree(PACK / "agents", self.home / "agents")
        records = [{"path": str(p), "kind": "agent"} for p in (self.home / "agents").glob("*.toml")]
        records += [{"path": str(p), "kind": "skill"} for p in self.source.rglob("*") if p.is_file()]
        shared.save(self.kit / "install-manifest.json", {
            "files": records, "skillRoot": str(self.source), "agentRoot": str(self.home / "agents")})
        shared.write_file(self.kit / "manifest/mcp-servers.json", (PACK / "manifest/mcp-servers.json").read_bytes())
        self.config = {"skills": {"config": [{"path": str(self.source / "web-search-extraction/SKILL.md"),
                                              "enabled": False}]}}
        self.profile = self.base / "profile.json"
        self.cli_env = patch.dict(os.environ, {
            "USERPROFILE": str(self.user), "HOME": str(self.user), "CLAUDE_CONFIG_DIR": str(self.claude),
            "LOCALAPPDATA": str(self.user / "local"), "APPDATA": str(self.user / "roaming"),
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "HTTP_PROXY": "http://127.0.0.1:9",
            "HTTPS_PROXY": "http://127.0.0.1:9", "ANTHROPIC_API_KEY": "", "ANTHROPIC_AUTH_TOKEN": "",
            "NO_PROXY": "127.0.0.1,localhost"})
        self.cli_env.start()
        self.addCleanup(self.cli_env.stop)

    def skills(self):
        shared.sync_skills(self.home, self.user, self.claude, self.state, self.config)

    def test_skill_lifecycle(self):
        custom = self.claude / "skills/feishu-doc/SKILL.md"
        shared.write_file(custom, b"personal")
        hub = self.user / ".codex/skill-hub-updater/state.json"
        shared.save(hub, {"skills": {"demo": {"files": [{"path": "SKILL.md"}]}}})
        shared.write_file(self.source / "demo/SKILL.md", b"first")
        self.skills()
        self.assertFalse((self.claude / "skills/web-search-extraction").exists())
        self.assertEqual(custom.read_bytes(), b"personal")
        self.assertEqual(len(list((self.claude / "agents").glob("usb-*.md"))), 7)
        self.assertNotIn("ALL_TOOLS", (self.claude / "skills/image-2/SKILL.md").read_text(encoding="utf8"))
        agent = self.claude / "agents/usb-content.md"
        agent.write_text("personal change", encoding="utf8")
        (self.source / "demo/SKILL.md").write_bytes(b"updated")
        self.skills()
        self.assertEqual((self.claude / "skills/demo/SKILL.md").read_bytes(), b"updated")
        shared.save(hub, {"skills": {}})
        self.skills()
        self.assertFalse(os.path.lexists(self.claude / "skills/demo"))
        self.assertEqual((self.source / "demo/SKILL.md").read_bytes(), b"updated")
        self.assertEqual(agent.read_text(), "personal change")

    def test_explicit_effort_recheck_changes_only_selected_fields(self):
        wire = "local-extra-fixture/claude-sonnet-5-5"
        native = {"name":"claude-opus-5-5","labelOverride":"My Opus"}
        other = {"name":"local-extra-other/claude-sonnet-5-5","maxEffort":"low"}
        row = {"name":wire,"labelOverride":"My Kimi","supports1m":True}
        data = {"inferenceModels":[native, row, other],"locale":"zh-CN","modelDiscoveryEnabled":False}
        shared.save(self.profile, data)
        for cap in ("high","medium",None):
            fields = {"behavesAs":"claude-sonnet-5-5","maxEffort":cap} if cap else None
            shared.manage_models(self.profile, self.state, {"operation":"pickerOptions","options":{wire:fields}})
            expected = dict(data, inferenceModels=[native, dict(row, **(fields or {})), other])
            self.assertEqual(shared.read_json(self.profile), expected)
        shared.manage_models(self.profile,self.state,{"operation":"nativeOnly","directory":[native]})
        self.assertEqual(shared.read_json(self.profile),dict(data, inferenceModels=[native]))

    def test_mixed_picker_append_reopen_and_reset_preserve_native_default(self):
        endpoint = "inferenceGatewayBaseUrl"
        native = [{"name": f"claude-{family}-5-5", "labelOverride": label}
                  for family, label in (("opus", "My Opus"), ("haiku", "Haiku"), ("sonnet", "Sonnet"))]
        profile = {endpoint: "https://404token.xyz", "inferenceModels": native,
                   "inferenceCredentialHelper":"original.ps1", "other": {"keep": True}}
        shared.save(self.profile, profile)
        wire = "local-extra/claude-sonnet-5-5"
        extra = {"name": wire, "labelOverride": "Gemini 4 Neon"}
        request = {"operation":"add","model":wire,"entry":extra, "relayUrl":"http://127.0.0.1:18443", "relayHelper":"local.exe"}
        shared.manage_models(self.profile, self.state, request)
        reopened = shared.read_json(self.profile)
        self.assertEqual(reopened, dict(profile, inferenceGatewayBaseUrl=request["relayUrl"],
                                        inferenceCredentialHelper="local.exe", inferenceModels=native+[extra]))
        before = self.profile.read_bytes()
        shared.manage_models(self.profile, self.state, request)
        self.assertEqual(before, self.profile.read_bytes())
        shared.manage_models(self.profile, self.state, {"operation":"reset"})
        self.assertEqual(shared.read_json(self.profile), profile)
        legacy = dict(profile, inferenceModels=["gemini-4-neon"] + native)
        shared.save(self.profile, legacy)
        shared.manage_models(self.profile, self.state, dict(request, replaceLegacyId="gemini-4-neon"))
        self.assertEqual(shared.read_json(self.profile)["inferenceModels"], [extra]+native)
        shared.manage_models(self.profile, self.state, {"operation":"reset"})
        self.assertEqual(shared.read_json(self.profile), legacy)

        shared.save(self.profile, profile)
        custom = {"name": "local-extra-6b696d692d6b322e35/claude-sonnet-5-5", "labelOverride": "kimi-k2.5"}
        shared.manage_models(self.profile, self.state, dict(request, model=custom["name"], entry=custom))
        personal = shared.read_json(self.profile)
        personal["inferenceModels"] = [custom] + native
        shared.save(self.profile, personal)
        shared.manage_models(self.profile, self.state, {"operation":"reset"})
        self.assertEqual(shared.read_json(self.profile), personal)

    def test_upgrade_raw_models_then_resume_or_roll_back_with_original_default(self):
        import venv
        venv.EnvBuilder().create(self.kit / "runtime/python-env")
        source = ROOT / "src-tauri/src/app"
        # Exercise the shipped selection, journal, sync and Python writer. Only
        # the physical desktop switch and one injected write failure are simulated.
        script = r"""
$ErrorActionPreference='Stop'
$ast=[Management.Automation.Language.Parser]::ParseFile($env:QA_SOURCE,[ref]$null,[ref]$null)
foreach($f in $ast.EndBlock.Statements | Where-Object Name -in 'CompleteSelection','PutText','SetDesktopHelper','ReadJson','SyncShared','SyncForDesktop','TestPickerTarget'){
    . ([scriptblock]::Create($f.Extent.Text))
}
$write=(Get-Command PutText).ScriptBlock
$base=$env:QA_BASE
$journal=Join-Path $base 'desktop-pending.json'
$selection=Join-Path $base 'desktop-version'
$profilePath=Join-Path $base 'profile.json'
$record=Join-Path $base 'connection.json'
$helper=Join-Path $base 'script.ps1'
$nativeHelper=Join-Path $base 'helper.exe'
$runtime=$base
function PutText($path,$text){
    if ($path -eq $selection -and $text -ceq '6.28899.6.0'){
        if ($env:QA_MODE -ceq 'interrupt'){exit 89}
        if ($env:QA_MODE -ceq 'fail'){throw 'write failed after model commit'}
    }
    & $write $path $text
}
function SelectDesktop($version){$script:exe=$version;$script:classic=$version -ceq '1.4758.0.0';$script:selectedPair=$version+'/'+$(if($classic){'2.1.119'}else{'2.1.330'})}
function FindClassicGit {'fixture'}
function OtherDesktopRunning {$false}
function RuntimeReady {$true}
function WaitForDesktop($path,[switch]$seed){}
function SyncForDesktop($kind){}
CompleteSelection (ReadJson $journal)
"""
        native_exe = str(self.base / "helper.exe")
        Path(native_exe).touch()
        shared.save(self.base / "connection.json", {"credentialHostVersion":3, "modelRelayHelperVersion":2})
        driver = self.base / "driver.ps1"
        driver.write_text(script, encoding="utf-8-sig")
        preferred = {"name":"gemini-4-neon","labelOverride":"My Neon"}
        native = "claude-opus-5-5"
        profile = {"inferenceModels":[preferred,native], "inferenceGatewayBaseUrl":"https://404token.xyz",
                   "inferenceCredentialHelper":native_exe, "personal":7}
        model = "glm-5.3-flash"
        receipt = self.base / "shared/models.json"
        journal = self.base / "desktop-pending.json"
        selection = self.base / "desktop-version"
        request = {"operation":"migrate","entries":{"gemini-4-neon":"local-extra/claude-sonnet-5-5",
                   model:"local-extra/claude-opus-5-5"},"relayUrl":"http://127.0.0.1:18443"}
        env = {**os.environ, "QA_SOURCE":str(source/"claude_desktop.ps1"),"QA_BASE":str(self.base),
               "CAM_CLAUDE_CODEX_HOME":str(self.home),"CAM_CLAUDE_SHARED":(source/"claude_shared.py").read_text("utf8"),
               "CAM_CLAUDE_PICKER_PAIRS":(source/"claude_picker_pairs.json").read_text("utf8")}
        shell = Path(os.environ["SystemRoot"])/"System32/WindowsPowerShell/v1.0/powershell.exe"
        def run(mode, payload):
            result = subprocess.run([shell,"-NoProfile","-ExecutionPolicy","RemoteSigned","-File",driver],env=dict(env,QA_MODE=mode,CAM_CLAUDE_MODEL_REQUEST=payload),capture_output=True)
            return result.returncode
        for mode in ("fail", "interrupt"):
            shared.save(self.profile,profile)
            shared.manage_models(self.profile, self.base/"shared", {"operation":"add","model":model,"entry":model})
            old_profile, old_receipt = shared.read_json(self.profile), shared.read_json(receipt)
            selection.write_text("1.4758.0.0")
            shared.save(journal,{"from":"1.4758.0.0","to":"6.28899.6.0"})
            self.assertEqual(run(mode, ""),55)
            self.assertEqual(shared.read_json(self.profile),old_profile)
            self.assertEqual(run(mode,json.dumps(request)),35 if mode=="fail" else 89)
            if mode == "fail":
                self.assertEqual(shared.read_json(self.profile),old_profile)
                self.assertEqual(shared.read_json(receipt),old_receipt)
                self.assertEqual(selection.read_text(),"1.4758.0.0")
            else:
                self.assertEqual(run("resume",""),0)
                self.assertEqual(selection.read_text(),"6.28899.6.0")
                result = shared.read_json(self.profile)
                expected_preferred = dict(preferred, name=request["entries"][preferred["name"]])
                self.assertEqual(result["inferenceModels"],[expected_preferred,native,{"name":request["entries"][model],"labelOverride":model}])
                self.assertEqual(result["inferenceCredentialHelper"],native_exe)
                self.assertEqual(result["inferenceGatewayBaseUrl"],request["relayUrl"])
                self.assertEqual(result["personal"],7)
                shared.manage_models(self.profile,self.base/"shared",{"operation":"reset"})
                self.assertEqual(shared.read_json(self.profile)["inferenceModels"],[expected_preferred,native])
            self.assertFalse(journal.exists())
            receipt.unlink(missing_ok=True)

    def test_worker_adds_first_mixed_entry_and_reopens_the_same_profile(self):
        # Run the actual models/status worker and its Python writer in a disposable profile.
        import venv
        venv.EnvBuilder().create(self.kit / "runtime/python-env")
        local = Path(os.environ["LOCALAPPDATA"])
        shared.write_file(local / "CodexAppManager/usb-codex-home/config.toml", b"# installed test account")
        base = local / "CodexAppManager/claude-desktop"
        helper = base / "Get-UsbClaudeCredential.ps1"
        shared.write_file(helper, b"# fixture")
        shared.save(base / "connection.json", {"identity":"fixture", "pipe":"pipe"})
        shared.write_file(base / "desktop-version", b"6.28899.6.0")
        shared.write_file(base / "shared/ready-v1", b"fixture|pipe|shared-v4")
        shared.save(self.base / "6.28899.6.0/release.json", {})
        private_local = base / "user-data/Local"
        library = private_local / "Claude-3p/configLibrary"
        profile_id = "00000000-0000-4000-8000-000000157210"
        path = library / (profile_id+".json")
        shared.save(library / "_meta.json", {"appliedId":profile_id})
        for name in ("Claude", "Claude-3p"):
            shared.save(private_local / name / "claude_desktop_config.json", {"deploymentMode":"3p"})
        native = ["claude-opus-5-5","claude-sonnet-5-5","claude-haiku-5-5"]
        original = {"inferenceProvider":"gateway","inferenceGatewayBaseUrl":"https://404token.xyz",
                    "inferenceCredentialHelper":str(helper),"inferenceModels":native,"theme":"existing"}
        shared.save(path,original)
        wire = "local-extra/claude-sonnet-5-5"
        entry = {"name":wire,"labelOverride":"Gemini 4 Neon"}
        url = "http://127.0.0.1:18443"
        args = {"operation":"add","model":wire,"entry":entry,"relayUrl":url}
        script = (ROOT / "src-tauri/src/app/claude_desktop.ps1").read_text(encoding="utf-8")
        overrides = r"""
        $machineRoot=$env:QA_BASE
        function SelectDesktop { $script:runtime=$base; $script:classic=$false }
        function RuntimeReady { $true }
        """
        head, main = script.split("try {\n    $syncOnly=",1)
        driver = self.base/"worker.ps1"
        driver.write_text(head+overrides+"\ntry {\n    $syncOnly="+main,encoding="utf-8-sig")
        env = {**os.environ, "CAM_CLAUDE_ID":"fixture","CAM_CLAUDE_PIPE":"pipe","QA_BASE":str(self.base),
               "CAM_CLAUDE_CODEX_HOME":str(self.home),"CAM_CLAUDE_MODEL_REQUEST":json.dumps(args),
               "CAM_CLAUDE_SHARED":(ROOT/"src-tauri/src/app/claude_shared.py").read_text(encoding="utf-8")}
        def run(action):
            shell = Path(os.environ["SystemRoot"])/"System32/WindowsPowerShell/v1.0/powershell.exe"
            return subprocess.run([shell,"-NoProfile","-ExecutionPolicy","RemoteSigned","-File",driver],
                                  env=dict(env,CAM_CLAUDE_ACTION=action), capture_output=True).returncode
        self.assertEqual(run("models"),52)
        self.assertEqual(shared.read_json(path),original)
        env["CAM_CLAUDE_HELPER_EXE"] = "Zml4dHVyZQ=="
        self.assertEqual(run("models"),0)
        saved = shared.read_json(path)
        self.assertEqual(saved["inferenceModels"],native+[entry])
        self.assertEqual(saved["inferenceGatewayBaseUrl"],url)
        self.assertEqual(saved["inferenceCredentialHelper"], str(base/"Get-UsbClaudeCredential.exe"))
        self.assertEqual(run("status"),12)
        self.assertEqual(run("models"),0)
        self.assertEqual(shared.read_json(path),saved)
        options = {"behavesAs":"claude-sonnet-5-5","maxEffort":"high"}
        env["CAM_CLAUDE_MODEL_REQUEST"] = json.dumps({"operation":"pickerOptions","options":{
            wire:options, "local-extra/claude-opus-5-5":options}})
        self.assertEqual(run("models"),0)
        upgraded = dict(saved, inferenceModels=native + [dict(entry, **options)])
        self.assertEqual(shared.read_json(path), upgraded)
        previous_write = path.stat().st_mtime_ns
        self.assertEqual(run("models"),0)
        self.assertEqual(path.stat().st_mtime_ns, previous_write)
        env["CAM_CLAUDE_MODEL_REQUEST"] = json.dumps({"operation":"reset"})
        self.assertEqual(run("models"),0)
        self.assertEqual(shared.read_json(path), original)

    @unittest.skipUnless(os.name == "nt", "Windows desktop worker")
    def test_managed_desktop_and_code_write_history_only_under_the_private_user_root(self):
        # Launch a real child with the production worker; only the Desktop itself is a fixture.
        app = ROOT / "src-tauri/src/app/claude_desktop.ps1"
        head = app.read_text(encoding="utf-8").split("try {\n    $syncOnly=", 1)[0]
        driver = self.base / "open.ps1"
        driver.write_text(head + r"""
function SetNativeDefaults {}
function RunningApp {
    if ([IO.File]::Exists($env:QA_OBSERVED)) {
        [pscustomobject]@{Id=123;MainWindowHandle=1;Responding=$true}
    }
}
WaitForDesktop $env:QA_DESKTOP
""", encoding="utf-8-sig")
        src = self.base / "Desktop.cs"
        src.write_text(r"""
using System;
using System.IO;
class Desktop {
    static void Main(string[] args) {
        string local = Environment.GetEnvironmentVariable("LOCALAPPDATA");
        string roaming = Environment.GetEnvironmentVariable("APPDATA");
        string code = Environment.GetEnvironmentVariable("CLAUDE_CONFIG_DIR");
        string desktop = Environment.GetEnvironmentVariable("CLAUDE_USER_DATA_DIR");
        foreach (var file in new[] {Path.Combine(desktop, @"local-agent-mode-sessions\chat.json"),
                Path.Combine(code, @"projects\fixture\chat.jsonl")}) {
            Directory.CreateDirectory(Path.GetDirectoryName(file));
            File.WriteAllText(file, "test conversation");
        }
        File.WriteAllLines(Environment.GetEnvironmentVariable("QA_OBSERVED"),
            new[] { local, roaming, code, desktop, args[0] });
    }
}""", encoding="utf-8")
        image = self.base / "Desktop.exe"
        compiler = Path(os.environ["SystemRoot"]) / "Microsoft.NET/Framework64/v4.0.30319/csc.exe"
        subprocess.run([compiler, "/nologo", "/target:winexe", f"/out:{image}", src], check=True)
        observed = self.base / "paths.txt"
        shell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
        run = subprocess.run([shell, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "RemoteSigned", "-File", driver],
                       env=dict(os.environ, QA_OBSERVED=str(observed), QA_DESKTOP=str(image)),
                       capture_output=True, timeout=50)
        self.assertEqual(run.returncode, 0, run.stderr.decode(errors="replace"))
        local = Path(os.environ["LOCALAPPDATA"])
        root = local / "CodexAppManager/claude-desktop/user-data"
        desktop = root / "Local/Claude-3p"
        self.assertEqual(observed.read_text(encoding="utf-8-sig").splitlines(), [
            str(root / "Local"), str(root / "Roaming"), str(root / "Code"), str(desktop),
            "--user-data-dir=" + str(desktop)])
        self.assertTrue((desktop / "local-agent-mode-sessions/chat.json").is_file())
        self.assertTrue((root / "Code/projects/fixture/chat.jsonl").is_file())
        self.assertFalse((local / "Claude-3p/local-agent-mode-sessions/chat.json").exists())
        self.assertFalse((self.claude / "projects/fixture/chat.jsonl").exists())

    def test_explicit_and_recovered_model_defaults_are_local(self):
        first = {"name": "claude-haiku-5-5", "supports1m": True}
        second = "claude-sonnet-5"
        extra = {"name": "claude-opus-4-8", "labelOverride": "My Opus"}
        codex = self.home / "config.toml"
        codex.write_text('model = "gpt-6.1-terra"')
        for initial in ({"other": 7}, {"inferenceModels": [first, second], "other": 7}):
            shared.save(self.profile, initial)
            shared.save(self.state / "models.json", [first])
            shared.manage_models(self.profile, self.state, {"operation": "default", "model": second, "directory": [first, second]})
            shared.manage_models(self.profile, self.state, {"operation": "add", "model": extra["name"], "entry": extra})
            self.assertEqual(shared.read_json(self.profile)["inferenceModels"], [second, first, extra])
            shared.manage_models(self.profile, self.state, {"operation": "reset"})
            self.assertEqual(shared.read_json(self.profile), initial)
            self.assertEqual(codex.read_text(), 'model = "gpt-6.1-terra"')

    def test_first_add_preserves_default_and_repeat_is_idempotent(self):
        initial = {"unrelated": "keep"}
        shared.save(self.profile, initial)
        native = ["sonnet", {"name": "sonnet[1m]", "supports1m": True}, "haiku"]
        request = {"operation":"add","model":"routed","entry":{"name":"routed"},"directory":native}
        shared.manage_models(self.profile,self.state,request)
        self.assertEqual(shared.read_json(self.profile)["inferenceModels"], native + [{"name":"routed"}])
        before = self.profile.read_bytes()
        shared.manage_models(self.profile,self.state,request)
        self.assertEqual(before, self.profile.read_bytes())
        shared.manage_models(self.profile,self.state,{"operation":"reset"})
        self.assertEqual(shared.read_json(self.profile), initial)

    def test_model_recovery_and_personal_edit(self):
        shared.save(self.profile, {"unrelated": "keep"})
        request = {"operation": "default", "model": "haiku-full", "directory": ["opus-full", "haiku-full"]}
        save = shared.save
        def fail_profile(path, value):
            if path == self.profile:
                raise OSError("interrupted")
            save(path, value)
        with patch.object(shared, "save", side_effect=fail_profile), self.assertRaises(OSError):
            shared.manage_models(self.profile,self.state,request)
        shared.manage_models(self.profile,self.state,request)
        current = shared.read_json(self.profile)
        self.assertFalse(current["modelDiscoveryEnabled"])
        current["inferenceModels"].append("personal")
        shared.save(self.profile,current)
        shared.manage_models(self.profile,self.state,{"operation":"reset"})
        self.assertIn("personal", shared.read_json(self.profile)["inferenceModels"])

    @unittest.skipUnless(os.name == "nt", "Windows desktop worker")
    def test_legacy_open_upgrades_once_before_launch(self):
        shared.write_file(Path(os.environ["LOCALAPPDATA"]) / "CodexAppManager/usb-codex-home/config.toml", b"# installed test account")
        stamp = self.base / "ready-v1"
        trace = self.base / "calls"
        stamp.write_text("fixture|pipe")
        version = "6.28899.2.0"
        (self.base / "desktop-version").write_text(version)
        shared.save(self.base / version / "release.json", {})
        shared.save(self.base / "connection.json", {"identity": "fixture", "pipe": "pipe"})
        (self.base / "helper.ps1").touch()
        shared.save(self.base / "profile.json", {"inferenceCredentialHelper": str(self.base / "helper.ps1"), "builtinBrowserEnabled": False})
        harness = r"""
$ErrorActionPreference='Stop'
$base=$env:QA_BASE; $machineRoot=$base; $action=$env:CAM_CLAUDE_ACTION
$selection=Join-Path $base 'desktop-version'; $journal=Join-Path $base 'pending'
$bundledVersion='1.4758.0.0'
$helper=Join-Path $base 'helper.ps1'; $record=Join-Path $base 'connection.json'
$nativeHelper=Join-Path $base 'helper.exe'; $profilePath=Join-Path $base 'profile.json'; $failure=27
$sharedReady=Join-Path $base 'ready-v1'; $exe='fixture'; $connection=$env:QA_CREDENTIAL
$ast=[Management.Automation.Language.Parser]::ParseFile($env:QA_WORKER,[ref]$null,[ref]$null)
foreach($fn in $ast.EndBlock.Statements | Where-Object Name -in 'PutText','ReadJson','SyncForDesktop','InstallNativeCredentialHost','SetDesktopHelper','SetMissingBrowserDefault'){
    . ([scriptblock]::Create($fn.Extent.Text))
}
function Get-Item { return $null }
function SelectDesktop { $script:classic=$env:QA_CLASSIC -eq '1' }
function SelectedProfileMatches { $true }
function ProfileReady { $true }
function RuntimeReady { $true }
function RestoreSeedProtocol {}
function Show-InstallStep {}
function RunningApp {}
function OtherDesktopRunning { $false }
function Note($s){[IO.File]::AppendAllText((Join-Path $base 'calls'),$s+',')}
function ConfigureDesktopProvider { Note 'profile'; if($env:QA_FAIL){throw 'fixture'} }
function SyncShared($kind){
    Note $kind
    if($env:QA_FAIL){PutText $sharedReady 'fixture|pipe|components-pending';throw 'fixture'}
    PutText $sharedReady ($env:CAM_CLAUDE_ID+'|'+$env:CAM_CLAUDE_PIPE+'|shared-v4')
}
function WaitForDesktop {Note 'open'; return 1234}
. ([scriptblock]::Create($ast.EndBlock.Statements[-1].Extent.Text))
"""
        env = {**os.environ, "QA_BASE": str(self.base), "QA_WORKER": str(ROOT / "src-tauri/src/app/claude_desktop.ps1"),
               "CAM_CLAUDE_ACTION": "open", "CAM_CLAUDE_ID": "fixture", "CAM_CLAUDE_PIPE": "pipe"}
        def run(part, fail="", action="open"):
            result = subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", harness],
                                  env={**env, "CAM_CLAUDE_ACTION": action, "CAM_CLAUDE_PREPARE_PART": part, "QA_CREDENTIAL": "placeholder", "QA_FAIL": fail},
                                  capture_output=True, timeout=20).returncode
            return 0 if result == (0x40000000 | 1234) else result
        self.assertEqual(run("desktop"), 48)
        self.assertFalse(trace.exists())
        self.assertEqual(run("upgrade-shared", "1"), 29)
        self.assertEqual(stamp.read_text(), "fixture|pipe")
        self.assertEqual(run("upgrade-shared"), 0)
        self.assertEqual(stamp.read_text(), "fixture|pipe|shared-v4")
        self.assertEqual(run("desktop"), 0)
        self.assertEqual(trace.read_text(), "profile,profile,prepare,open,open,")
        # A normal preparation of an already updated desktop keeps its selection;
        # only the explicit local switch creates a replacement transaction.
        before_binding = (self.base / "connection.json").read_bytes()
        profile_path = self.base / "profile.json"
        before_profile = profile_path.read_bytes()
        self.assertEqual(run("desktop", action="prepare"), 42)
        self.assertFalse((self.base / "pending").exists())
        self.assertEqual((self.base / "desktop-version").read_text(), version)
        env["CAM_CLAUDE_USE_BUNDLED"] = "1"
        self.assertEqual(run("desktop", action="prepare"), 41)
        shared.save(self.base / "1.4758.0.0/release.json", {})
        self.assertEqual(run("desktop", action="prepare"), 42)
        self.assertEqual(shared.read_json(self.base / "pending"), {"from":version,"to":"1.4758.0.0"})
        self.assertEqual((self.base / "connection.json").read_bytes(), before_binding)
        self.assertEqual(profile_path.read_bytes(), before_profile)
        (self.base / "pending").unlink()
        env.pop("CAM_CLAUDE_USE_BUNDLED")
        for legacy, part in (("models-v2", "prepare"), ("shared-v3", "connections")):
            stamp.write_text("fixture|pipe|" + legacy)
            self.assertEqual(run("desktop", action="status"), 15)
            self.assertEqual(run("desktop"), 48)
            self.assertEqual(run("upgrade-shared", "1"), 0)
            self.assertEqual(stamp.read_text(), "fixture|pipe|components-pending")
            self.assertEqual(run("desktop", action="status"), 15)
            self.assertEqual(run("desktop"), 0)
            self.assertTrue(trace.read_text().endswith(part + ",open,open,"))
            self.assertEqual(run("desktop", action="capabilities"), 0)
            self.assertEqual(run("desktop", action="status"), 12)

        # An already-configured RC2 machine upgrades only its helper on first open.
        env["QA_CLASSIC"] = "1"
        version = "1.4758.0.0"
        (self.base / "desktop-version").write_text(version)
        shared.save(self.base / version / "release.json", {})
        native = self.base / "helper.exe"
        native.write_bytes(b"previous")
        profile = self.base / "profile.json"
        shared.save(profile, {"inferenceCredentialHelper": str(native), "inferenceModels": ["existing"]})
        record = self.base / "connection.json"
        binding = {"identity": "fixture", "pipe": "pipe", "credential": "opaque-fixture"}
        shared.save(record, binding)
        self.assertEqual(run("desktop"), 52)
        env["CAM_CLAUDE_HELPER_EXE"] = "invalid-base64"
        self.assertEqual(run("desktop"), 27)
        self.assertEqual(shared.read_json(record), binding)
        self.assertEqual(native.read_bytes(), b"previous")
        env["CAM_CLAUDE_HELPER_EXE"] = "bmV3"
        self.assertEqual(run("desktop"), 0)
        self.assertEqual(native.read_bytes(), b"new")
        self.assertEqual(shared.read_json(record), {**binding, "credentialHostVersion": 3})
        env.pop("CAM_CLAUDE_HELPER_EXE")
        self.assertEqual(run("desktop"), 0)
        self.assertEqual(shared.read_json(profile)["inferenceModels"], ["existing"])

    def test_update_and_rollback_sync_tools_without_projecting_models(self):
        import venv

        runtime = self.home / "codex-agent-kit/runtime/python-env"
        venv.EnvBuilder(with_pip=False).create(runtime)
        profile = self.base / "claude-profile.json"
        shared.save(profile, {"inferenceModels": ["claude-opus-5", "claude-sonnet-5"]})
        codex = self.home / "config.toml"
        codex.write_text("model = 'gpt-6.1-terra'\n", encoding="utf8")
        snapshot = [p.read_bytes() for p in (codex, profile)]
        script = r"""
$ErrorActionPreference='Stop'
$base=$env:QA_BASE; $profilePath=Join-Path $base 'claude-profile.json'; $action='update'
$sharedReady=Join-Path $base 'ready'; $journal=Join-Path $base 'pending'
$selection=Join-Path $base 'selected'; $runtime=$base; $exe='qa'
$ast=[Management.Automation.Language.Parser]::ParseFile($env:QA_WORKER,[ref]$null,[ref]$null)
$env:CAM_CLAUDE_PICKER_PAIRS=Get-Content -Raw (Join-Path (Split-Path $env:QA_WORKER) 'claude_picker_pairs.json')
foreach ($fn in $ast.EndBlock.Statements | Where-Object Name -in 'SyncShared','SyncForDesktop','CompleteSelection','PutText','TestPickerTarget','ReadJson'){
    . ([scriptblock]::Create($fn.Extent.Text))
}
function Show-InstallStep {}
function OtherDesktopRunning { $false }
function SelectDesktop($version) {
    $script:selected=$version
    $script:selectedPair=if ($version -eq 'new') {'6.28899.6.0/2.1.330'} else {'1.4758.0.0/2.1.119'}
}
function SetDesktopHelper {}
function WaitForDesktop {}
function RuntimeReady { return ($script:selected -eq 'old' -or $env:QA_FAIL -eq '0') }
CompleteSelection ([pscustomobject]@{from='old';to='new'})
"""
        trace = self.base / "parts"
        # Only the packaged Python handoff is observed. Selection and SyncShared
        # above execute the production worker's upgrade and rollback logic.
        observe = "import pathlib,sys; p=pathlib.Path(sys.argv[4])/'parts'; p.open('a').write(sys.argv[1]+'\\n')"
        for fail, code, selected in [("0", 0, "new"), ("1", 35, "old")]:
            trace.unlink(missing_ok=True)
            (self.base / "pending").touch()
            env = dict(os.environ, QA_BASE=str(self.base), QA_FAIL=fail,
                       QA_WORKER=str(ROOT / "src-tauri/src/app/claude_desktop.ps1"),
                       CAM_CLAUDE_CODEX_HOME=str(self.home), CAM_CLAUDE_SHARED=observe,
                       CAM_CLAUDE_ID="fixture", CAM_CLAUDE_PIPE="fixture")
            result = subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script],
                                    env=env, capture_output=True, timeout=30)
            self.assertEqual(result.returncode, code, result.stderr)
            self.assertEqual(trace.read_text().splitlines(), ["skills", "connections"])
            self.assertEqual((self.base / "selected").read_text(encoding="utf-8-sig"), selected)
            self.assertFalse((self.base / "pending").exists())
            self.assertEqual([p.read_bytes() for p in (codex, profile)], snapshot)

    @unittest.skipUnless(CLI, "bundled Code executable required")
    def test_native_code(self):
        hub_skill = self.source / "hub-demo/SKILL.md"
        shared.write_file(hub_skill, b"---\nname: hub-demo\ndescription: An offline test skill.\n---\nSay hello.")
        shared.save(self.user / ".codex/skill-hub-updater/state.json",
                    {"skills":{"hub-demo":{"files":[{"path":"SKILL.md"}]}}})
        self.skills()
        # The initialize control request lists commands and agents without sending a model prompt.
        request = {"type": "control_request", "request_id": "qa", "request": {"subtype": "initialize", "hooks": {}}}
        child = subprocess.run([CLI, "--print", "--input-format", "stream-json", "--output-format", "stream-json",
                                "--verbose", "--no-session-persistence", "--strict-mcp-config",
                                "--mcp-config", '{"mcpServers":{}}'], input=json.dumps(request) + "\n",
                               cwd=self.state, capture_output=True, encoding="utf8", timeout=45)
        events = [json.loads(line) for line in child.stdout.splitlines() if line.startswith("{")]
        reply = next(e["response"]["response"] for e in events if e.get("type") == "control_response")
        commands = {v["name"] for v in reply["commands"]}
        expected = {d.name for d in self.source.iterdir() if (d / "SKILL.md").is_file()} - {"web-search-extraction"}
        self.assertEqual(expected - commands, set())
        self.assertNotIn("web-search-extraction", commands)
        self.assertTrue({"usb-" + p.stem for p in (PACK / "agents").glob("*.toml")} <= {v["name"] for v in reply["agents"]})

        contract = shared.read_json(PACK / "manifest/feishu-tools.json")
        shared.save(self.kit / "manifest/feishu-tools.json", contract)
        defs = {}
        for name, wrapper in (("media_generation", "start-media-generation-mcp.ps1"), ("feishu", "start-feishu-mcp.ps1")):
            args = ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(self.kit / "bin" / wrapper)]
            if name == "feishu":
                args += ["-PackageCache", str(self.kit / "runtime/feishu"), "-Domain", "https://open.feishu.cn", "-AuthMode", "tenant"]
            defs[name] = {"command": "powershell.exe", "args": args, "enabled": True}
        self.config["mcp_servers"] = defs
        global_config = self.claude / ".claude.json"
        def sync():
            shared.sync_servers(self.home, global_config, self.state, self.config, CLI, self.base)
        sync()
        # Upgrade a previously managed bare-name registration and execute the new
        # absolute command with Windows PowerShell absent from the child PATH.
        shell = str(Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe")
        self.assertEqual({s["command"] for s in shared.read_json(global_config)["mcpServers"].values()}, {shell})
        previous = shared.read_json(global_config)
        for spec in previous["mcpServers"].values():
            spec["command"] = "powershell.exe"
        shared.save(global_config, previous)
        shared.save(self.state / "servers.json", previous["mcpServers"])
        # The source still uses the old name, as did the previous manager.
        sync()
        self.assertEqual({s["command"] for s in shared.read_json(global_config)["mcpServers"].values()}, {shell})
        for spec in defs.values():
            spec["command"] = shell
        sync()
        servers = shared.read_json(global_config)["mcpServers"]
        self.assertEqual({s["command"] for s in servers.values()}, {shell})
        self.assertEqual(set(servers), {"media_generation", "feishu"})
        self.assertEqual(servers["feishu"]["env"]["CODEX_USB_FEISHU_SETUP_ENTRY"], str(self.base / "CodexEntryShim.exe"))
        self.check_real_servers(servers)
        self.assertIn("ToolSearch", (self.claude / "rules/usb-media-tools.md").read_text(encoding="utf8"))
        remote_specs = {s["id"]: s["url"] for s in shared.read_json(PACK / "manifest/mcp-servers.json")["servers"]
                        if s.get("transport") == "streamable-http"}
        self.assertEqual(set(remote_specs), {"cloudflare", "figma", "linear", "notion"})
        for name, url in remote_specs.items():
            defs[name] = {"enabled": True, "url": url}
        sync()
        registered = shared.read_json(global_config)["mcpServers"]
        for name, url in remote_specs.items():
            self.assertEqual(registered[name], {"type": "http", "url": url})
            defs[name]["enabled"] = False
        defs["media_generation"]["enabled"] = False
        defs["feishu"]["enabled"] = False
        sync()
        self.assertFalse(shared.read_json(global_config).get("mcpServers"))
        self.assertFalse((self.claude / "rules/usb-media-tools.md").exists())

    def check_real_servers(self, servers):
        for filename in ("start-media-generation-mcp.ps1", "media-generation-mcp.py",
                         "start-feishu-mcp.ps1", "feishu-tenant-server.cjs"):
            shared.write_file(self.kit / "bin" / filename, (PACK / "mcp" / filename).read_bytes())
        runtime = self.kit / "runtime"
        subprocess.run([sys.executable, "-m", "venv", "--without-pip", str(runtime / "python-env")], check=True)
        archives = PACK / "runtime/bundled"
        with zipfile.ZipFile(archives / "node-v22.22.0-win-x64.zip") as archive:
            archive.extract("node-v22.22.0-win-x64/node.exe", runtime)
        with zipfile.ZipFile(archives / "feishu-node-modules.zip") as archive:
            archive.extractall(runtime / "feishu")
        # Exercise the production PowerShell -> bundled Python hand-off as used by joint setup.
        toml = []
        for name, spec in self.config["mcp_servers"].items():
            toml += [f"[mcp_servers.{name}]", "command = " + json.dumps(spec["command"]), "args = " + json.dumps(spec["args"], ensure_ascii=False)]
        shared.write_file(self.home / "config.toml", "\n".join(toml).encode())
        shared.save(self.profile, {"inferenceModels": [{"name": "claude-haiku-5-5"}]})
        ps = r"""
$ErrorActionPreference = 'Stop'
$tokens=$null; $errs=$null
$ast = [Management.Automation.Language.Parser]::ParseFile($env:QA_WORKER, [ref]$tokens, [ref]$errs)
foreach ($fn in $ast.FindAll({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -in 'PutText','Show-InstallStep','SyncShared'}, $false)) {
    . ([scriptblock]::Create($fn.Extent.Text))
}
$runtime=$env:QA_RUNTIME; $profilePath=$env:QA_PROFILE; $base=$env:QA_BASE
$sharedReady=Join-Path $base 'shared\ready-v1'
SyncShared 'prepare'
"""
        worker_dir = ROOT / "src-tauri/src/app"
        subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", ps], check=True,
                       capture_output=True, timeout=60, env={**os.environ,
                       "QA_WORKER": str(worker_dir / "claude_desktop.ps1"), "QA_RUNTIME": str(CLI.parent),
                       "QA_PROFILE": str(self.profile), "QA_BASE": str(self.state.parent),
                       "CAM_CLAUDE_MEDIA": str(self.base / "payload/claude"), "CAM_CLAUDE_ID": "fixture",
                       "CAM_CLAUDE_PIPE": "test", "CAM_CLAUDE_CODEX_HOME": str(self.home),
                       "CAM_CLAUDE_SHARED": (worker_dir / "claude_shared.py").read_text(encoding="utf8")})
        self.assertEqual((self.state / "ready-v1").read_text(), "fixture|test|shared-v4")
        # The official CLI opens both transports using the persisted user configuration.
        health = subprocess.run([CLI, "mcp", "list"], cwd=self.state, capture_output=True,
                                encoding="utf8", timeout=60, check=True)
        for name, server in servers.items():
            self.assertTrue(any(name in line and "Connected" in line for line in health.stdout.splitlines()), name)
            env = {k: v for k, v in os.environ.items() if not k.startswith(("MEDIA_", "FEISHU_"))}
            with subprocess.Popen([server["command"], *server["args"]], cwd=self.state,
                                  env={**env, "PATH": str(Path(os.environ["SystemRoot"]) / "System32"), **server.get("env", {})}, text=True, encoding="utf8",
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as proc:
                with ThreadPoolExecutor(1) as reader:
                    def message(method, params, req_id=None):
                        msg = {"jsonrpc": "2.0", "method": method, "params": params}
                        if req_id is not None:
                            msg["id"] = req_id
                        proc.stdin.write(json.dumps(msg) + "\n")
                        proc.stdin.flush()
                        if req_id is not None:
                            line = reader.submit(proc.stdout.readline).result(timeout=25)
                            return json.loads(line)["result"]
                    try:
                        message("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                "clientInfo": {"name": "offline-test", "version": "1"}}, 1)
                        message("notifications/initialized", {})
                        names = {row["name"] for row in message("tools/list", {}, 2)["tools"]}
                        if name == "feishu":
                            self.assertIn("connect", names)
                        else:
                            self.assertIn("media_capabilities", names)
                            result = message("tools/call", {"name": "media_capabilities", "arguments": {}}, 3)
                            self.assertFalse(result.get("isError", False))
                            self.assertTrue(json.loads(result["content"][0]["text"])["success"])
                    finally:
                        proc.stdin.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
