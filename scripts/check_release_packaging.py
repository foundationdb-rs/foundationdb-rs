#!/usr/bin/env python3
"""Package and build every publishable crate the way release-plz publishes it.

release-plz runs `cargo publish -p <crate> --features <publish_features>` for
each crate, and only at release time. A crate whose `publish_features` are
wrong (for example a feature the crate no longer has) is only caught then, after
some crates are already on crates.io.

This script reads `release-plz.toml` and, for every publishable workspace
crate:

1. packages all of them with `cargo package --no-verify` in one call, so
   cargo resolves unpublished sibling versions through a local registry
   (cargo >= 1.90);
2. unpacks each `.crate` and builds it on its own with that crate's
   `publish_features`, with siblings patched to their unpacked packages.

Step 2 is what `cargo publish` verifies. It runs per crate because one
`cargo package` call applies every `--features` flag to every crate.

Usage: scripts/check_release_packaging.py
"""

import json
import os
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run(args, **kwargs):
    print("+", " ".join(str(a) for a in args), flush=True)
    subprocess.run(args, check=True, **kwargs)


def main() -> int:
    config = tomllib.loads((ROOT / "release-plz.toml").read_text())
    package_config = {p["name"]: p for p in config.get("package", [])}

    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT
        )
    )
    target_dir = Path(metadata["target_directory"])

    crates = {}
    for package in metadata["packages"]:
        name = package["name"]
        # `publish = false` in Cargo.toml shows up as an empty registry list.
        if package.get("publish") == []:
            continue
        if package_config.get(name, {}).get("publish") is False:
            continue
        crates[name] = package["version"]

    package_args = ["cargo", "package", "--no-verify", "--allow-dirty"]
    for name in crates:
        package_args += ["-p", name]
    run(package_args, cwd=ROOT)

    with tempfile.TemporaryDirectory(prefix="release-packaging-") as tmp:
        tmp = Path(tmp)
        for name, version in crates.items():
            with tarfile.open(target_dir / "package" / f"{name}-{version}.crate") as tar:
                tar.extractall(tmp, filter="data")

        patches = []
        for name, version in crates.items():
            path = json.dumps(str(tmp / f"{name}-{version}"))
            patches += ["--config", f"patch.crates-io.{name}.path={path}"]

        env = dict(os.environ, CARGO_TARGET_DIR=str(target_dir / "release-packaging"))
        failed = []
        for name, version in crates.items():
            features = package_config.get(name, {}).get("publish_features", [])
            args = ["cargo", "build", *patches]
            if features:
                args += ["--features", ",".join(features)]
            print(f"::group::{name} {version}", flush=True)
            try:
                run(args, cwd=tmp / f"{name}-{version}", env=env)
            except subprocess.CalledProcessError:
                failed.append(name)
            print("::endgroup::", flush=True)

    if failed:
        print(f"::error::these crates fail to build as published: {', '.join(failed)}")
        return 1
    print(f"all {len(crates)} publishable crates build as published")
    return 0


if __name__ == "__main__":
    sys.exit(main())
