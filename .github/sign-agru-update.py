import base64
import json
import os
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import quote

root = Path("release-assets")
repo = os.environ["GITHUB_REPOSITORY"]
version = os.environ["VERSION"]
tag = os.environ["TAG"]
if repo.casefold() != "sarmazu/meetily-agru" or tag != f"agru-v{version}":
    raise SystemExit("Updater artifacts must belong to the AGRU release tag.")
for name in ("TAURI_SIGNING_PRIVATE_KEY", "TAURI_SIGNING_PRIVATE_KEY_PASSWORD"):
    if not os.environ.get(name):
        raise SystemExit(f"Missing {name}.")
config = json.loads(Path("frontend/src-tauri/tauri.conf.json").read_text())
if config["version"] != version:
    raise SystemExit("Updater manifest version differs from the app version.")
public_key = config["plugins"]["updater"]["pubkey"]
signer = sys.argv[1]

installer_patterns = {
    "darwin-aarch64-app": "*.app.tar.gz",
    "windows-x86_64-msi": "*.msi",
    "windows-x86_64-nsis": "*-setup.exe",
    "linux-x86_64-deb": "*.deb",
    "linux-x86_64-appimage": "*.AppImage",
}
platforms = {}
with TemporaryDirectory() as temp:
    key_path = Path(temp) / "agru.pub"
    key_path.write_bytes(base64.b64decode(public_key, validate=True))
    signature_path = Path(temp) / "asset.minisig"
    for target, pattern in installer_patterns.items():
        matches = sorted(root.glob(pattern))
        if len(matches) != 1 or not matches[0].stat().st_size:
            raise SystemExit(f"Expected exactly one nonempty {pattern}.")
        asset = matches[0]
        result = subprocess.run(
            [signer, "signer", "sign", str(asset)], capture_output=True,
        )
        if result.returncode:
            raise SystemExit(f"Tauri signing failed for {asset.name}. Check the AGRU signing secrets.")
        signature = asset.with_name(asset.name + ".sig").read_text().strip()
        signature_path.write_bytes(base64.b64decode(signature, validate=True))
        subprocess.run(
            ["minisign", "-Vm", str(asset), "-p", str(key_path), "-x", str(signature_path)],
            check=True,
        )
        platforms[target] = {
            "url": f"https://github.com/{repo}/releases/download/{tag}/{quote(asset.name)}",
            "signature": signature,
        }

platforms["darwin-aarch64"] = platforms["darwin-aarch64-app"]
platforms["windows-x86_64"] = platforms["windows-x86_64-nsis"]
manifest = {"version": version, "platforms": platforms}
(root / "latest.json").write_text(json.dumps(manifest, indent=2) + "\n")
