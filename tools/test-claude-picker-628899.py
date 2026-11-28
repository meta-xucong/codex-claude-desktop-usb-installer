"""Replay the gateway picker from the original Windows 6.28899.2 EXE, offline."""
import argparse
import json
from pathlib import Path
import re
import runpy
import struct
import subprocess
import zipfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("installer", type=Path)
    parser.add_argument("profile", type=Path, help="saved QA inferenceModels list with Gemini and a Sonnet control")
    args = parser.parse_args()
    relay = runpy.run_path(str(Path(__file__).with_name("claude-update-relay-sync.py")))
    with args.installer.open("rb") as source:
        resource = relay["PEResource"](source, *relay["squirrel_resource"](source))
        with zipfile.ZipFile(resource) as dist, dist.open("AnthropicClaude-6.28899.2-full.nupkg") as package:
            with zipfile.ZipFile(package) as app:
                archive = app.read("lib/net45/resources/app.asar")

    header = json.loads(archive[16:16 + struct.unpack_from("<I", archive, 12)[0]])
    module = header["files"][".vite"]["files"]["build"]["files"]["index.chunk-C6TxG41H.js"]
    start = 8 + struct.unpack_from("<I", archive, 4)[0] + int(module["offset"])
    js = archive[start:start + module["size"]].decode()
    # Keep the release's family IDs, provider-specific validation and final list filter together.
    # These anchors deliberately fail if a different build is supplied.
    families = re.search(r'\bid=(\["sonnet"[^\]]*\])', js)
    if not families:
        raise ValueError("Cannot locate the vendor model families")
    validation = js[js.index("var uEt=RegExp("):js.index("var W=e=>e,", js.index("function Zf("))]
    resolver = js[js.index("function ffr("):js.index("function pfr(", js.index("function ffr("))]
    entries = json.loads(args.profile.read_text(encoding="utf-8-sig"))["inferenceModels"]
    assert any("gemini-4-neon" in row["name"] for row in entries)
    assert any(row["name"] == "claude-sonnet-5-5" for row in entries)
    # Names come from discovery for every fixture ID, just as in the captured profile.
    script = """
        const discovered = entries.map(entry => ({id: entry.name, name: entry.name}));
        for (const adminList of [undefined, entries]) {
            const ids = ffr("gateway", {adminList, discovered}).map(row => row.id);
            if (JSON.stringify(ids) !== JSON.stringify(["claude-sonnet-5-5"]))
                throw Error("Unexpected picker result: " + JSON.stringify(ids));
        }
    """
    program = "const id=" + families[1] + ";" + validation + resolver + script
    runner = """
        const {program, entries} = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
        require("node:vm").runInNewContext(program, {entries}, {timeout: 2000});
    """
    subprocess.run(["node", "-e", runner], input=json.dumps({"program": program, "entries": entries}),
                   text=True, check=True)
    print("PASS: original gateway picker retains only the Sonnet control in discovery and explicit-list modes.")


if __name__ == "__main__":
    main()
