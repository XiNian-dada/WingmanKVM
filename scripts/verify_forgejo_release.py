#!/usr/bin/env python3
"""Exercise release archives and publication failure paths without a live API."""

import json
import shutil
import subprocess
import tarfile
import tempfile
import urllib.error
from pathlib import Path

from package_release import ROOT, TARGETS, package
from publish_forgejo_release import publish


class FakeClient:
    def __init__(self, fail_upload=False, published=False, draft_commit=None):
        self.calls = []
        self.assets = []
        self.fail_upload = fail_upload
        self.published = published
        self.draft_commit = draft_commit
        self.draft = True

    def request(self, method, path, data=None, content_type=None):
        self.calls.append((method, path, data))
        if method == "GET" and "/tags/" in path:
            if self.published or self.draft_commit:
                return {"id": 1, "draft": not self.published, "target_commitish": self.draft_commit}
            raise urllib.error.HTTPError(path, 404, "not found", {}, None)
        if method == "POST" and path == "/releases":
            assert data["draft"] is True
            self.draft_commit = data["target_commitish"]
            self.prerelease = data["prerelease"]
            return {"id": 1, "draft": True, "target_commitish": self.draft_commit}
        if method == "GET" and path.endswith("/assets"):
            return self.assets
        if method == "POST" and "/assets?name=" in path:
            if self.fail_upload:
                raise urllib.error.HTTPError(path, 500, "interrupted", {}, None)
            self.assets.append({"name": path.split("name=")[1], "size": len(data)})
            return self.assets[-1]
        if method == "PATCH":
            assert len(self.assets) == 6
            assert data == {"draft": False}
            self.draft = False
            return {"html_url": "https://forgejo.example/release"}
        raise AssertionError((method, path))


def rejected(action, expected):
    try:
        action()
    except expected:
        return
    raise AssertionError("expected rejection")


def main():
    with tempfile.TemporaryDirectory(prefix="wingmankvm-release-test.") as scratch:
        root = Path(scratch) / "source"
        root.mkdir()
        for name in ("deploy", "docs", "components"):
            shutil.copytree(ROOT / name, root / name, ignore=shutil.ignore_patterns("target", "__pycache__", "*.pyc", ".DS_Store"))
        for name in ("LICENSE", "README.md", "README.en.md", "CHANGELOG.md"):
            shutil.copy2(ROOT / name, root / name)
        (root / "scripts").mkdir()
        shutil.copy2(ROOT / "scripts/get.sh", root / "scripts/get.sh")
        (root / "Cargo.toml").write_text('[package]\nname = "fixture"\nversion = "9.8.7-rc.1"\n')
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        subprocess.run(["git", "-C", str(root), "add", "deploy", "docs", "components", "scripts", "LICENSE", "README.md", "README.en.md", "CHANGELOG.md", "Cargo.toml"], check=True)
        subprocess.run(["git", "-C", str(root), "-c", "user.name=Release Fixture", "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false", "commit", "-qm", "release fixture"], check=True)
        commit = subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"], text=True).strip()
        for target in TARGETS:
            binary = root / "target" / target / "release/wingmankvm"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"fixture-binary-" + target.encode())
            binary.chmod(0o755)
        # Untracked credentials/build files must not enter the source archive.
        (root / ".env").write_text("fixture-only\n")
        output = Path(scratch) / "release"
        package(root, output, "https://forgejo.example", "owner/repo", commit)
        for target in TARGETS:
            with tarfile.open(output / f"wingmankvm-v9.8.7-rc.1-{target}.tar.gz") as archive:
                assert archive.getmember("wingmankvm").mode & 0o111
                assert archive.getmember("deploy/install.sh").isfile()
                for name in ("COPYING", "AUTHORS", "SOURCE.txt", "ENCODER-LICENSE"):
                    assert archive.getmember("licenses/h264-native/" + name).isfile()
        with tarfile.open(output / "wingmankvm-v9.8.7-rc.1-source.tar.gz") as archive:
            assert not any("/.env" in name or "/target/" in name for name in archive.getnames())
            assert any(name.endswith("vendor/x264-31e19f92.tar.gz") for name in archive.getnames())
        info = json.loads((output / "BUILD_INFO.json").read_text())
        assert info["commit"] == commit
        supplied_source = Path(scratch) / "exact-source.tar.gz"
        shutil.copy2(output / "wingmankvm-v9.8.7-rc.1-source.tar.gz", supplied_source)
        archive_output = Path(scratch) / "archive-release"
        package(root, archive_output, "https://forgejo.example", "owner/repo", commit, supplied_source)
        assert (archive_output / "wingmankvm-v9.8.7-rc.1-source.tar.gz").read_bytes() == supplied_source.read_bytes()
        client = FakeClient()
        publish(client, output, "v9.8.7-rc.1", commit, "9.8.7-rc.1")
        assert not client.draft and client.prerelease
        assert not any(method == "DELETE" for method, _, _ in client.calls)
        interrupted = FakeClient(fail_upload=True)
        rejected(lambda: publish(interrupted, output, "v9.8.7-rc.1", commit, "9.8.7-rc.1"), urllib.error.HTTPError)
        assert interrupted.draft and not any(method == "PATCH" for method, _, _ in interrupted.calls)
        existing = FakeClient(published=True)
        rejected(lambda: publish(existing, output, "v9.8.7-rc.1", commit, "9.8.7-rc.1"), ValueError)
        assert all(method == "GET" for method, _, _ in existing.calls)
        rejected(lambda: publish(FakeClient(), output, "v1.0.0", commit, "9.8.7-rc.1"), ValueError)
        rejected(lambda: publish(FakeClient(draft_commit="a" * 40), output, "v9.8.7-rc.1", commit, "9.8.7-rc.1"), ValueError)
        corrupted = output / "get.sh"
        corrupted.write_bytes(corrupted.read_bytes() + b"corruption")
        untouched = FakeClient()
        rejected(lambda: publish(untouched, output, "v9.8.7-rc.1", commit, "9.8.7-rc.1"), ValueError)
        assert not untouched.calls
    print("Forgejo release archives and failure paths: ok")


if __name__ == "__main__":
    main()
