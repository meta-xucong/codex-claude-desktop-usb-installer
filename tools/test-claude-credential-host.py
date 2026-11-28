"""Windows regression for the private stdout contract used by Claude Desktop."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


APP = Path(__file__).resolve().parents[1] / "src-tauri/src/app"


@unittest.skipUnless(os.name == "nt", "Windows PowerShell credential host")
class CredentialHost(unittest.TestCase):
    def test_powershell_result_and_exit_status(self):
        win = Path(os.environ["SystemRoot"])
        csc = win / "Microsoft.NET/Framework64/v4.0.30319/csc.exe"
        dll = win / ("Microsoft.NET/assembly/GAC_MSIL/System.Management.Automation/"
                     "v4.0_3.0.0.0__31bf3856ad364e35/System.Management.Automation.dll")
        product = (APP / "claude_credential.ps1").read_text(encoding="utf-8-sig")
        # Isolate the production serialization branch after USB authorization.
        # Only the temporary credential below is available to this fixture.
        tail = product[product.index("    $secure = ConvertTo-SecureString"): ]
        fixture = """
$ErrorActionPreference='Stop'
try {
    $nativeHost=$true
    if ($env:FIXTURE_CASE -eq 'denied') {exit 1}
    if ($env:FIXTURE_CASE -eq 'throw') {throw 'fixture failure'}
    if ($env:FIXTURE_CASE -eq 'optional') {
        $null=Get-Item -LiteralPath (Join-Path $env:LOCALAPPDATA 'absent') -ErrorAction SilentlyContinue
    }
    $record=@{credential=(ConvertFrom-SecureString (ConvertTo-SecureString 'offline-fixture' -AsPlainText -Force))}
""" + tail
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            script = root / "fixture.ps1"
            exe = root / "host.exe"
            def build(body):
                script.write_text(body, encoding="utf-8-sig")
                subprocess.run([csc, "/nologo", "/platform:x64", "/target:exe",
                                f"/r:{dll}", f"/resource:{script},credential.ps1",
                                f"/out:{exe}", APP / "ClaudeCredentialHost.cs"], check=True)

            def run(case):
                return subprocess.run([exe], env={**os.environ, "LOCALAPPDATA": tmp,
                                      "FIXTURE_CASE": case}, capture_output=True, timeout=20)

            build(fixture)
            for case in ("success", "optional"):
                with self.subTest(case=case):
                    result = run(case)
                    self.assertEqual(result.returncode, 0)
                    self.assertEqual(json.loads(result.stdout), {"token": "offline-fixture"})
                    self.assertEqual(result.stderr, b"")
            for case in ("denied", "throw"):
                with self.subTest(case=case):
                    result = run(case)
                    self.assertEqual((result.returncode, result.stdout), (1, b""))
            # Unmodified product script, invoked outside the managed desktop.
            build(product)
            result = run("unauthorized-parent")
            self.assertEqual((result.returncode, result.stdout), (1, b""))


if __name__ == "__main__":
    unittest.main()
