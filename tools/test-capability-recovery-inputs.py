"""Windows installer argv and historical model-sync recovery regressions."""
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest


PACK = Path(__file__).resolve().parents[1] / "installer-pack"
MERGE = runpy.run_path(str(PACK / "replace-pack-config.py"))
SHELL = Path(os.environ.get("SystemRoot", "C:/Windows")) / "System32/WindowsPowerShell/v1.0/powershell.exe"
PROVIDER = 'model_provider = "fixture"'
PROVIDER_TABLE = '[model_providers.fixture]\nname = "Fixture"\nbase_url = "https://fixture.invalid"'
OLD_POLICY = f'{MERGE["MODEL_BEGIN"]} model = "preferred" {MERGE["MODEL_END"]}'


class Recovery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=PACK.parent / "tmp")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.backups = self.root / "kit/backups"
        self.backups.mkdir(parents=True)
        self.config = self.root / "config.toml"
        self.backup = self.backups / "config.toml.model-sync.20261124T120000Z.bak"

    def damaged(self, *, retired=False):
        suffix = PROVIDER_TABLE + '\n[profiles.personal]\nmodel = "keep"\n'
        prefix = PROVIDER + ("\nmodel = 'retired'" if retired else "")
        self.backup.write_text(prefix + "\n" + suffix, encoding="utf-8-sig")
        return PROVIDER + OLD_POLICY + " ".join(suffix.splitlines()) + "\n"

    def test_matching_preimage_only(self):
        for retired in (False, True):
            old = self.damaged(retired=retired)
            (self.backups / "config.toml.model-sync.newer.bak").write_text(PROVIDER + "\n[personal]")
            fixed = MERGE["recover_model_sync"](old, self.backups)
            parsed = tomllib.loads(fixed)
            self.assertEqual(parsed["model"], "preferred")
            self.assertEqual(parsed["profiles"]["personal"]["model"], "keep")
            self.assertEqual(parsed["model_providers"]["fixture"]["name"], "Fixture")
            self.assertEqual(MERGE["recover_model_sync"](fixed, self.backups), fixed)
        with self.assertRaises(MERGE["UnmatchedModelBackup"]):
            MERGE["recover_model_sync"](old.replace("Fixture", "Changed"), self.backups)

    def test_ambiguous_backups_and_literal_marker(self):
        original = PROVIDER + "\n" + PROVIDER_TABLE + "\n# comment\n[extra]\n"
        self.backup.write_text(original, encoding="utf-8")
        other = self.backups / "config.toml.model-sync.other.bak"
        other.write_text(original.replace("# comment\n[extra]", "# comment [extra]"), encoding="utf-8")
        damaged = PROVIDER + OLD_POLICY + " ".join(original.splitlines()[1:]) + "\n"
        with self.assertRaises(MERGE["UnmatchedModelBackup"]):
            MERGE["recover_model_sync"](damaged, self.backups)
        sample = 'note = """example\n' + damaged.rstrip() + '"""\n'
        self.assertEqual(MERGE["recover_model_sync"](sample, self.backups), sample)

    @unittest.skipUnless(os.name == "nt", "Windows PowerShell")
    def test_repair_preserves_later_changes_and_access_policy(self):
        old = self.damaged()
        text = self.backup.read_text(encoding="utf-8-sig").replace(
            PROVIDER + "\n", PROVIDER + "\nmodel = 'retired'\napproval_policy = \"on-request\"\n")
        self.backup.write_text(text, encoding="utf-8")
        old = old.replace(MERGE["MODEL_END"], MERGE["MODEL_END"] + 'approval_policy = "on-request" ')
        self.config.write_text(old + '\n[profiles.personal]\nmodel = "changed"\n', encoding="utf-8")
        fragment = self.root / "fragment.toml"
        fragment.write_text("[mcp_servers.media_generation]\nenabled = true\n")
        args = [str(SHELL), "-NoProfile", "-ExecutionPolicy", "RemoteSigned", "-File",
                str(PACK / "configure-codex.ps1"), "-GeneratedFragment", str(fragment),
                "-TargetUserProfile", str(self.root), "-TargetCodexHome", str(self.root),
                "-KitHome", str(self.backups.parent), "-PythonExe", sys.executable,
                "-ReplaceExisting", "-EnableFullAccess"]
        subprocess.run(args, cwd=self.root, check=True, capture_output=True)
        parsed = tomllib.loads(self.config.read_text(encoding="utf-8-sig"))
        self.assertEqual(parsed["approval_policy"], "on-request")
        self.assertNotIn("sandbox_mode", parsed)
        self.assertTrue(parsed["mcp_servers"]["media_generation"]["enabled"])
        self.assertEqual(parsed["profiles"]["personal"]["model"], "changed")
        self.assertEqual(parsed["model_providers"]["fixture"]["base_url"], "https://fixture.invalid")
        self.backup.unlink()
        self.config.write_text(old, encoding="utf-8")
        before = self.config.read_bytes()
        self.assertNotEqual(subprocess.run(args, cwd=self.root, capture_output=True).returncode, 0)
        self.assertEqual(self.config.read_bytes(), before)

    @unittest.skipUnless(os.name == "nt", "Windows PowerShell")
    def test_native_multiselect_reaches_renderer(self):
        shutil.copy2(PACK / "install-all.ps1", self.root)
        child = (PACK / "install-to-codex.ps1").read_text(encoding="utf-8-sig").split("$ErrorActionPreference =", 1)[0]
        # Keep the production parameter declarations and list decoding. Replace
        # deployment with the real renderer to observe the final three lists.
        child += """
$ErrorActionPreference = 'Stop'
$renderArgs = @{OutputPath="$PSScriptRoot/fragment.toml"; TargetUserProfile=$PSScriptRoot;
    TargetCodexHome=$PSScriptRoot; Overwrite=$true; EnableRemoteMcps=$EnabledRemoteMcps; EnableSkills=$EnableSkills}
$null = & $env:QA_RENDER @renderArgs
[IO.File]::WriteAllText("$PSScriptRoot/inputs.json",(@{skills=@($EnableSkills);apis=@($EnabledApiServices)}|ConvertTo-Json))
"""
        (self.root / "install-to-codex.ps1").write_text(child, encoding="utf-8-sig")
        env = {**os.environ, "PATH": str(SHELL.parents[2]), "QA_RENDER": str(PACK / "render-codex-config.ps1")}
        ids = ["linear", "notion", "figma", "cloudflare"]
        for count in (0, 1, 2, 4):
            args = [str(SHELL), "-NoProfile", "-ExecutionPolicy", "RemoteSigned", "-File", str(self.root / "install-all.ps1")]
            if count:
                args += ["-EnabledRemoteMcps", ",".join(ids[:count])]
            if count == 4:
                args += ["-EnableSkills", "image-2,feishu-doc", "-EnabledApiServices", "dashscope-web-search"]
            result = subprocess.run(args, env=env, cwd=self.root, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr.decode("mbcs", errors="replace"))
            servers = tomllib.loads((self.root / "fragment.toml").read_text(encoding="utf-8-sig"))["mcp_servers"]
            self.assertEqual([name for name in ids if servers[name]["enabled"]], ids[:count])
            decoded = json.loads((self.root / "inputs.json").read_bytes())
            self.assertEqual(decoded["skills"], ["image-2", "feishu-doc"] if count == 4 else [])
            self.assertEqual(decoded["apis"], ["dashscope-web-search"] if count == 4 else [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
