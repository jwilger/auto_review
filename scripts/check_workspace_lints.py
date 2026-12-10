"""Require every Cargo workspace member to inherit the shared lint policy."""

import json
import pathlib
import subprocess
import sys
import tomllib


def main():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version=1"],
        text=True,
    ))
    members = set(metadata["workspace_members"])
    missing = []
    for package in metadata["packages"]:
        if package["id"] not in members:
            continue
        manifest = pathlib.Path(package["manifest_path"])
        with manifest.open("rb") as source:
            config = tomllib.load(source)
        if config.get("lints", {}).get("workspace") is not True:
            missing.append(manifest)
    for manifest in sorted(missing):
        print(f"{manifest}: must inherit workspace lints with [lints] workspace = true", file=sys.stderr)
    return bool(missing)


if __name__ == "__main__":
    sys.exit(main())
