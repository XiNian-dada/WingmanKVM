#!/usr/bin/env python3
"""Publish a complete Forgejo release, keeping interrupted uploads as drafts."""

import argparse
import hashlib
import json
import os
import re
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from check_release_version import check, read_cargo_version
from package_release import TARGETS


class Client:
    def __init__(self, server, repository, token):
        url = urllib.parse.urlsplit(server)
        if url.scheme != "https" or url.username or url.password or url.query or url.fragment:
            raise ValueError("Forgejo server must be a credential-free HTTPS URL")
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository):
            raise ValueError("expected owner/repository")
        self.base = f"{server.rstrip('/')}/api/v1/repos/{repository}"
        self.token = token
        self.opener = urllib.request.build_opener(NoRedirect())

    def request(self, method, path, data=None, content_type="application/json"):
        body = json.dumps(data).encode() if data is not None and content_type == "application/json" else data
        request = urllib.request.Request(self.base + path, data=body, method=method, headers={
            "Authorization": f"token {self.token}", "Content-Type": content_type,
            "Accept": "application/json", "User-Agent": "WingmanKVM-Release",
        })
        with self.opener.open(request, timeout=120) as response:
            return json.load(response)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def publish(client, directory, tag, commit, version):
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?", tag) or check(tag, version):
        raise ValueError("tag must match Cargo.toml exactly, with a v prefix")
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("expected full commit SHA")
    names = [f"wingmankvm-{tag}-{target}.tar.gz" for target in TARGETS]
    names += [f"wingmankvm-{tag}-source.tar.gz", "BUILD_INFO.json", "get.sh"]
    checksums = (directory / "SHA256SUMS").read_text().splitlines()
    expected = dict(line.split("  ", 1)[::-1] for line in checksums)
    if len(expected) != len(names) or set(expected) != set(names):
        raise ValueError("SHA256SUMS must cover exactly the release files")
    for name in names:
        file = directory / name
        with file.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != expected[name]:
                raise ValueError(f"checksum mismatch: {name}")
    info = json.loads((directory / "BUILD_INFO.json").read_text())
    if info["commit"] != commit or info["version"] != version:
        raise ValueError("artifact provenance does not match the source commit")
    names.append("SHA256SUMS")
    try:
        release = client.request("GET", "/releases/tags/" + urllib.parse.quote(tag, safe=""))
    except urllib.error.HTTPError as error:
        if error.code != 404:
            raise
        release = client.request("POST", "/releases", {
            "tag_name": tag, "target_commitish": commit, "name": f"WingmanKVM {tag}",
            "body": f"Source commit: `{commit}`\n\nARM64 and ARMv7 packages, corresponding source, and SHA256SUMS.\n"
                    "BUILD_INFO.json records the build; it is not a signed attestation.",
            "draft": True, "prerelease": "-" in version,
        })
    if not release["draft"]:
        raise ValueError("release is already published; refusing to replace its assets")
    if release["target_commitish"] != commit:
        raise ValueError("existing draft belongs to another commit")
    path = f"/releases/{release['id']}"
    assets = client.request("GET", path + "/assets")
    if any(asset["name"] not in names for asset in assets):
        raise ValueError("existing draft contains unrelated assets")
    if len({asset["name"] for asset in assets}) != len(assets):
        raise ValueError("existing draft contains duplicate assets")
    # Empty drafts can be retried; partial uploads require inspection.
    if assets:
        raise ValueError("draft has partial uploads; inspect them before retrying")
    for name in names:
        data = (directory / name).read_bytes()
        client.request("POST", path + "/assets?name=" + urllib.parse.quote(name), data,
                       "application/octet-stream")
    assets = client.request("GET", path + "/assets")
    uploaded = {asset["name"]: asset["size"] for asset in assets}
    if len(assets) != len(names) or uploaded != {name: (directory / name).stat().st_size for name in names}:
        raise ValueError("uploaded assets do not match the complete release")
    release = client.request("PATCH", path, {"draft": False})
    print(release["html_url"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, required=True)
    parser.add_argument("--server", required=True)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--commit", required=True)
    args = parser.parse_args()
    try:
        token = os.environ.get("FORGEJO_TOKEN", "")
        if not token:
            raise ValueError("FORGEJO_TOKEN is required")
        publish(Client(args.server, args.repository, token), args.directory, args.tag,
                args.commit, read_cargo_version(Path(__file__).resolve().parent.parent / "Cargo.toml"))
    except urllib.error.HTTPError as error:
        raise SystemExit(f"Forgejo release API returned HTTP {error.code}; any draft is preserved")
    except (ValueError, OSError) as error:
        raise SystemExit(str(error))
