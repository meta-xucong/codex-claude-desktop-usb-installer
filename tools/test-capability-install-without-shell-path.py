"""Windows integration test for the complete capability installer with no PowerShell on PATH."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tomllib

def check_model_sync_preserves_tables(pack, case, shell, env):
    catalog = json.loads((pack / "model-catalog.json").read_text(encoding="utf-8-sig"))
    for label, model in [("missing", None), ("retired", catalog["retiredModelIds"][0])]:
        home = case / ("model-" + label)
        home.mkdir()
        config = home / "config.toml"
        lines = ['model_provider = "fixture"']
        if model:
            lines.append("model = " + json.dumps(model))
        lines.extend(['[model_providers.fixture]', 'name = "Existing account"',
                      '[mcp_servers.local]', 'command = "existing.exe"'])
        config.write_text("\n".join(lines) + "\n", encoding="utf-8")
        expected = tomllib.loads(config.read_text(encoding="utf-8"))
        expected["model"] = catalog["preferredModel"]
        subprocess.run(
            [str(shell), "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "RemoteSigned",
             "-File", str(pack / "sync-model-catalog.ps1"), "-PackRoot", str(pack),
             "-TargetUserProfile", str(home), "-TargetCodexHome", str(home),
             "-KitHome", str(home / "kit"), "-PythonExe", sys.executable],
            env=env, cwd=case, stdout=subprocess.DEVNULL, check=True,
        )
        assert tomllib.loads(config.read_text(encoding="utf-8-sig")) == expected, label


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("pack", type=Path)
    parser.add_argument("previous_pack", type=Path)
    parser.add_argument("case", type=Path)
    parser.add_argument("installed_codex", type=Path)
    args = parser.parse_args()
    case = args.case.absolute()
    case.mkdir(parents=True, exist_ok=False)
    codex = args.installed_codex.resolve(strict=True)
    core_stat = codex.stat()
    system = Path(os.environ["SystemRoot"]) / "System32"
    shell = system / "WindowsPowerShell/v1.0/powershell.exe"
    # Each installer receives a different target from USERPROFILE; the product
    # consequently deploys to the explicit target without modifying HKCU.
    excluded_prefixes = (
        "CODEX_", "CAM_", "CLAUDE", "ANTHROPIC", "MEDIA_", "FEISHU_", "OPENAI_",
        "DASHSCOPE", "PYTHON", "PIP_",
    )
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith(excluded_prefixes)}
    env.update(
        PATH=str(system), CODEX_PYTHON=sys.executable, PIP_NO_INDEX="1",
        HTTP_PROXY="http://127.0.0.1:1", HTTPS_PROXY="http://127.0.0.1:1",
        PSModulePath=str(shell.parent / "Modules"),
    )
    for key in ("USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP"):
        directory = case / "process" / key
        directory.mkdir(parents=True)
        env[key] = str(directory)
    lookup = subprocess.run([str(system / "where.exe"), "powershell.exe"],
                            env=env, cwd=case, capture_output=True)
    assert lookup.returncode == 1, "PowerShell must be absent from PATH in this regression"
    subprocess.run(
        [sys.executable, "-c", "import sys,venv,ensurepip; assert sys.version_info[:2]==(3,12)"],
        env=env, cwd=case, check=True,
    )
    check_model_sync_preserves_tables(args.pack.resolve(), case, shell, env)

    def install(label, pack, profile):
        command = [
            str(shell), "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "RemoteSigned",
            "-File", str(pack.resolve() / "install-all.ps1"),
            "-TargetUserProfile", str(profile), "-TargetCodexHome", str(profile / "usb-home"),
            "-ProgressFile", str(case / f"{label}.stage"), "-ReplaceExisting",
            "-EnableFullAccess", "-EnableFeishu", "-EnableMediaGeneration",
        ]
        with (case / f"{label}.out").open("wb") as out, (case / f"{label}.err").open("wb") as err:
            return subprocess.run(command, env=env, cwd=case, stdout=out, stderr=err).returncode

    def check(profile):
        home = profile / "usb-home"
        report = json.loads((home / "codex-agent-kit/readiness.json").read_text(encoding="utf-8-sig"))
        config = tomllib.loads((home / "config.toml").read_text(encoding="utf-8-sig"))
        core, runtime = report["core"], report["runtime"]
        assert core["status"] == "ready" and report["config"]["merged"], report["config"]["status"]
        for name in ("node", "python", "feishu", "ffmpeg"):
            assert runtime[name]["health"] == "passed", (name, runtime[name].get("health"))
        media = report["connections"]["mediaGeneration"]
        assert media["registered"] and media["protocol"] == "passed" and media["runtime"] == "passed"
        for name in ("media_generation", "feishu"):
            server = config["mcp_servers"][name]
            assert Path(server["command"]) == shell and server["enabled"], name
        return dict(skills=core["installedSkills"], agents=core["installedAgents"],
                    python=runtime["python"]["health"], node=runtime["node"]["health"],
                    media=media["protocol"], feishu=runtime["feishu"]["health"],
                    config=report["config"]["status"])

    fresh = case / "fresh"
    first_exit = install("first", args.pack, fresh)
    assert first_exit == 0, "first install failed"
    first = check(fresh)
    (case / "first.json").write_text(json.dumps(first))

    recovery = case / "recover"
    home = recovery / "usb-home"
    home.mkdir(parents=True)
    account = b'{"OPENAI_API_KEY":"offline-qa-placeholder"}'
    auth = home / "auth.json"
    auth.write_bytes(account)
    config_file = home / "config.toml"
    config_file.write_text(
        'model_provider = "qa_fixture"\n[model_providers.qa_fixture]\n'
        'name = "QA retained"\nbase_url = "http://127.0.0.1:1/v1"\n', encoding="utf-8",
    )
    original_config = config_file.read_bytes()
    previous_exit = install("previous", args.previous_pack, recovery)
    assert previous_exit != 0 and config_file.read_bytes() == original_config
    assert b"CommandNotFoundException" in (case / "previous.err").read_bytes()
    assert auth.read_bytes() == account and not (home / "codex-agent-kit/readiness.json").exists()

    retry_exit = install("retry", args.pack, recovery)
    assert retry_exit == 0, "single retry failed"
    recovered = check(recovery)
    config = tomllib.loads(config_file.read_text(encoding="utf-8-sig"))
    assert config["model_provider"] == "qa_fixture"
    assert config["model_providers"]["qa_fixture"]["name"] == "QA retained"
    assert auth.read_bytes() == account
    stat = codex.stat()
    assert (stat.st_ino, stat.st_size, stat.st_mtime_ns) == (
        core_stat.st_ino, core_stat.st_size, core_stat.st_mtime_ns,
    )
    result = dict(fresh=first, recovery=recovered, previousExit=previous_exit, retryCount=1,
                  codexFilePreserved=True, accountBytesPreserved=True, providerPreserved=True,
                  powershellOnPath=False)
    (case / "result.json").write_text(json.dumps(result, indent=2))
    print(json.dumps(result))


if __name__ == "__main__":
    main()
