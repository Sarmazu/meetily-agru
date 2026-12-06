import json
import re
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]
tauri = json.loads((root / "frontend/src-tauri/tauri.conf.json").read_text())
frontend = json.loads((root / "frontend/package.json").read_text())
rust = tomllib.loads((root / "frontend/src-tauri/Cargo.toml").read_text())
lock = tomllib.loads((root / "Cargo.lock").read_text())
locked = next(
    (package["version"] for package in lock["package"] if package["name"] == "meetily"),
    None,
)
versions = {
    "Tauri": tauri["version"],
    "frontend": frontend["version"],
    "Rust": rust["package"]["version"],
    "Cargo.lock": locked,
}
version = tauri["version"]
if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version):
    raise SystemExit(f"Expected a three-component release version, got {version!r}")
if any(value != version for value in versions.values()):
    raise SystemExit(f"Application versions differ: {versions}")
print(version)
