#!/usr/bin/env python3
"""Package both ARM binaries and their corresponding source for Forgejo."""

import argparse
import hashlib
import io
import json
import re
import shutil
import subprocess
import tarfile
from pathlib import Path

from check_release_version import read_cargo_version

TARGETS = ("aarch64-unknown-linux-gnu", "armv7-unknown-linux-gnueabihf")
ROOT = Path(__file__).resolve().parent.parent


def package(root, output, server, repository, commit, source_archive=None):
    version = read_cargo_version(root / "Cargo.toml")
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?", version):
        raise ValueError("unsupported package version")
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("expected a full source commit SHA")
    output.mkdir(parents=True, exist_ok=True)
    source_url = f"{server.rstrip('/')}/{repository}/archive/{commit}.tar.gz"
    provenance = {
        "repository": f"{server.rstrip('/')}/{repository}",
        "commit": commit,
        "version": version,
        "workflow": ".forgejo/workflows/release.yml",
        "source_url": source_url,
    }
    (output / "BUILD_INFO.json").write_text(json.dumps(provenance, indent=2) + "\n")
    source_note = (
        "Complete corresponding source, including bundled codec sources and build scripts:\n"
        f"{source_url}\nSource commit: {commit}\n"
        f"Also distributed as wingmankvm-v{version}-source.tar.gz in this release.\n"
    ).encode()
    for target in TARGETS:
        binary = root / "target" / target / "release/wingmankvm"
        if not binary.is_file() or not binary.stat().st_size:
            raise ValueError(f"missing release binary: {target}")
        with tarfile.open(output / f"wingmankvm-v{version}-{target}.tar.gz", "w:gz") as archive:
            archive.add(binary, arcname="wingmankvm")
            archive.add(root / "deploy", arcname="deploy")
            for name in ("LICENSE", "README.md", "README.en.md", "CHANGELOG.md"):
                archive.add(root / name, arcname=name)
            for name in ("UPGRADE_RECOVERY.md", "JPEG_PROCESSING.md", "FORGEJO_RELEASE.md"):
                archive.add(root / "docs" / name, arcname=name)
            for src, dest in (
                ("components/wingman-jpeg-native/vendor/LICENSE.md", "licenses/jpeg-native/LICENSE.md"),
                ("components/wingman-jpeg-native/vendor/README.ijg", "licenses/jpeg-native/README.ijg"),
                ("components/wingman-jpeg-native/THIRD_PARTY.md", "licenses/jpeg-native/THIRD_PARTY.md"),
                ("components/wingman-jpeg/core-lab/LICENSE-MIT", "licenses/jpeg-rust/LICENSE-MIT"),
                ("components/wingman-jpeg/core-lab/LICENSE-APACHE", "licenses/jpeg-rust/LICENSE-APACHE"),
                ("components/wingman-jpeg/core-lab/LICENSE-IJG", "licenses/jpeg-rust/LICENSE-IJG"),
                ("components/wingman-h264-native/ENCODER-LICENSE", "licenses/h264-native/ENCODER-LICENSE"),
                ("components/wingman-h264-native/README.md", "licenses/h264-native/README.md"),
            ):
                archive.add(root / src, arcname=dest)
            with tarfile.open(root / "components/wingman-h264-native/vendor/x264-31e19f92.tar.gz") as x264:
                for name in ("AUTHORS", "COPYING"):
                    member = next(m for m in x264.getmembers() if m.name.count("/") == 1 and m.name.endswith("/" + name))
                    data = x264.extractfile(member).read()
                    info = tarfile.TarInfo("licenses/h264-native/" + name)
                    info.size = len(data)
                    archive.addfile(info, io.BytesIO(data))
            info = tarfile.TarInfo("licenses/h264-native/SOURCE.txt")
            info.size = len(source_note)
            archive.addfile(info, io.BytesIO(source_note))
        with tarfile.open(output / f"wingmankvm-v{version}-{target}.tar.gz") as archive:
            if not archive.getmember("deploy/install.sh").isfile():
                raise ValueError("installer must be a regular file")
    # Reuse the archive used to check out this exact commit in CI.
    source = output / f"wingmankvm-v{version}-source.tar.gz"
    if source_archive is not None:
        shutil.copyfile(source_archive, source)
    else:
        subprocess.run([
            "git", "-C", str(root), "archive", "--format=tar.gz",
            f"--prefix=wingmankvm-v{version}/", f"--output={source.resolve()}", commit,
        ], check=True)
    (output / "get.sh").write_bytes((root / "scripts/get.sh").read_bytes())
    names = [f"wingmankvm-v{version}-{target}.tar.gz" for target in TARGETS]
    names += [source.name, "BUILD_INFO.json", "get.sh"]
    with (output / "SHA256SUMS").open("w") as sums:
        for name in names:
            with (output / name).open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            sums.write(f"{digest}  {name}\n")
    print(f"Packaged v{version} for {', '.join(TARGETS)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--server", required=True)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--source-archive", type=Path)
    args = parser.parse_args()
    package(ROOT, args.output, args.server, args.repository, args.commit, args.source_archive)
