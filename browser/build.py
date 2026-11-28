"""Build the invite site into target/invite-site, with no runtime CDN dependencies."""
import json
import os
from pathlib import Path
import shutil
import subprocess


ROOT = Path(__file__).resolve().parents[1]
GUEST = ROOT / "browser"
SITE = ROOT / "target" / "invite-site"


def main():
    target = "wasm32-unknown-unknown"
    args = ["cargo", "build", "--manifest-path", str(GUEST / "Cargo.toml"),
            "--target", target, "--locked", "--release", "--message-format=json-render-diagnostics"]
    wasm = None
    with subprocess.Popen(args, cwd=GUEST, stdout=subprocess.PIPE, text=True, encoding="utf-8") as build:
        for line in build.stdout:
            msg = json.loads(line)
            if msg.get("reason") == "compiler-artifact" and "cdylib" in msg["target"]["crate_types"]:
                wasm = next((Path(p) for p in msg["filenames"] if p.endswith(".wasm")), wasm)
        if build.wait():
            raise SystemExit(build.returncode)
    if wasm is None:
        raise SystemExit("Cargo did not emit a browser guest .wasm")
    shutil.copytree(GUEST / "site", SITE, dirs_exist_ok=True)
    shutil.copytree(ROOT / "assets", SITE / "assets", dirs_exist_ok=True)
    subprocess.run([os.environ.get("WASM_BINDGEN", "wasm-bindgen"), "--target", "web", "--no-typescript",
                    "--out-name", "engawa_browser", "--out-dir", str(SITE / "pkg"), str(wasm)], check=True)
    print(SITE)


if __name__ == "__main__":
    main()
