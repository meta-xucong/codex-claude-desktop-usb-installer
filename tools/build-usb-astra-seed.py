"""Pack offline 'codex debug models' JSON from USB 50957 and native 0.177.4.
Both inputs must be from isolated, empty CODEX_HOME directories.
"""
import json
import sys
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

def models(path):
    return json.loads(Path(path).read_text(encoding="utf-8-sig"))["models"]

def main(old, new, output):
    original = models(old)
    astra, = (row for row in models(new) if row["slug"] == "gpt-6.3-astra")
    if len(original) != 14 or any(m["slug"] == astra["slug"] for m in original):
        raise ValueError("Expected a clean 50957 catalog")
    with ZipFile(output, "x") as z:
        for name, data in [("50957.json", original), ("astra.json", astra)]:
            raw = json.dumps(data, separators=(",", ":"), ensure_ascii=False)
            z.writestr(ZipInfo(name), raw, compress_type=ZIP_DEFLATED, compresslevel=9)

if __name__ == "__main__":
    main(*sys.argv[1:])
