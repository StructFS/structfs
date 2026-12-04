#!/usr/bin/env python3
"""Plan, validate and publish workspace releases: the crates, then the browser
host's npm package. Python 3.9+, no dependencies."""
import argparse
import base64
from collections import deque
import hashlib
from email.utils import parsedate_to_datetime
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
# The npm package released with the crates, at the workspace version (the
# version of the crate below, as scripts/check-browser-package.sh checks).
NPM_MANIFEST = ROOT / "featherweight/host/browser/package.json"
NPM_VERSION_CRATE = "featherweight-runtime"
NPM_REGISTRY = "https://registry.npmjs.org"


def run(*args, capture=False, env=None):
    return subprocess.run(args, cwd=ROOT, check=True, text=True,
                          env=None if env is None else {**os.environ, **env},
                          stdout=subprocess.PIPE if capture else None).stdout


def publishable(package):
    registries = package.get("publish")
    return registries is None or "crates-io" in registries


def npm_package(manifest=NPM_MANIFEST):
    """The npm package as a plan entry, read from its package.json."""
    data = json.loads(Path(manifest).read_text())
    return {"name": data["name"], "version": data.get("version"), "registry": "npm"}


def check_npm_version(npm, metadata):
    """A selected npm package is released at the workspace version only."""
    workspace = {p["name"]: p["version"] for p in metadata["packages"]}.get(NPM_VERSION_CRATE)
    if npm["version"] != workspace:
        raise ValueError(f"{npm['name']} package.json is {npm['version']}, "
                         f"the workspace ({NPM_VERSION_CRATE}) {workspace}")


def plan(metadata, only=(), exclude=(), npm=None):
    """(crates in dependency order, the npm package or None). The npm package
    is selected by its name, like a crate, and is released after them."""
    members = set(metadata["workspace_members"])
    packages = {p["name"]: p for p in metadata["packages"]
                if p["id"] in members and publishable(p)}
    names = set(packages) | ({npm["name"]} if npm else set())
    unknown = (set(only) | set(exclude)) - names
    if unknown:
        raise ValueError(f"unknown or nonpublishable packages: {sorted(unknown)}")
    selected = (set(only) if only else names) - set(exclude)
    if not selected:
        raise ValueError("no packages selected")
    npm_selected = npm if npm and npm["name"] in selected else None
    selected -= {npm["name"]} if npm else set()
    ordered, visiting, visited = [], set(), set()

    def visit(name):
        if name in visited:
            return
        if name in visiting:
            raise ValueError(f"dependency cycle at {name}")
        visiting.add(name)
        for dep in packages[name]["dependencies"]:
            # Versioned dev dependencies must also resolve when Cargo packages
            # each crate. Reject cycles rather than publish a partial graph.
            if dep.get("path") and not (dep.get("kind") == "dev" and dep.get("req") == "*"):
                if dep["name"] not in packages:
                    raise ValueError(f"{name} depends on nonpublishable {dep['name']}")
                if dep["name"] in selected:
                    visit(dep["name"])
        visiting.remove(name)
        visited.add(name)
        ordered.append(packages[name])

    for name in sorted(selected):
        visit(name)
    return ordered, npm_selected


def registry_versions(name):
    # Exact sparse-index entries, including older and yanked releases. Search
    # results and local tags are not evidence of publication.
    key = name.lower()
    prefix = "1" if len(key) == 1 else "2" if len(key) == 2 else (
        f"3/{key[0]}" if len(key) == 3 else f"{key[:2]}/{key[2:4]}")
    request = urllib.request.Request(f"https://index.crates.io/{prefix}/{key}",
                                     headers={"User-Agent": "StructFS-release-preflight"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return {entry["vers"]: entry for entry in
                    (json.loads(line) for line in response if line.strip())}
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return {}
        raise RuntimeError(f"registry lookup failed for {name}: HTTP {error.code}") from error
    except (urllib.error.URLError, TimeoutError) as error:
        raise RuntimeError(f"registry lookup failed for {name}: {error}") from error


def npm_versions(name):
    """Exact npm registry versions:
    {version: {"deprecated": bool, "removed": bool, "integrity": SRI or None}}.

    A version unpublished from npm stays in the packument's `time` map (or,
    for a whole unpublished package, in `time.unpublished.versions`) and can
    never be published again: it is listed as removed. The registry's CDN
    caches the document (a 404 included) for minutes and ignores
    `Cache-Control` request headers, so each lookup carries a unique query
    parameter to read the registry itself."""
    request = urllib.request.Request(f"{NPM_REGISTRY}/{urllib.parse.quote(name, safe='@')}"
                                     f"?_={time.time_ns()}",
                                     headers={"User-Agent": "StructFS-release-preflight",
                                              "Accept": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            document = json.load(response)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return {}
        raise RuntimeError(f"npm registry lookup failed for {name}: HTTP {error.code}") from error
    except (urllib.error.URLError, TimeoutError, ValueError) as error:
        raise RuntimeError(f"npm registry lookup failed for {name}: {error}") from error
    if not isinstance(document, dict):
        raise RuntimeError(f"npm registry lookup failed for {name}: not a package document")
    times = document.get("time") or {}
    removed = set(times) - {"created", "modified", "unpublished"}
    removed |= set((times.get("unpublished") or {}).get("versions") or [])
    versions = {v: {"deprecated": bool(entry.get("deprecated")), "removed": False,
                    "integrity": (entry.get("dist") or {}).get("integrity")}
                for v, entry in (document.get("versions") or {}).items()}
    for version in removed - versions.keys():
        versions[version] = {"deprecated": False, "removed": True, "integrity": None}
    return versions


def sri_sha512(path):
    """The npm `dist.integrity` of a tarball: its sha512 as a subresource-integrity string."""
    return "sha512-" + base64.b64encode(hashlib.sha512(Path(path).read_bytes()).digest()).decode()


def check_integrity(name, entry, integrity):
    """The registry's tarball is byte for byte the one built and tested here."""
    if entry.get("integrity") != integrity:
        raise RuntimeError(f"{name} on npm is not the tarball built and tested at this commit: "
                           f"registry {entry.get('integrity')}, local {integrity}")


def npm_refusal(name, entry):
    if entry.get("removed"):
        return f"{name} was unpublished from npm and that version cannot be reused; choose a new version"
    if entry.get("deprecated"):
        return f"{name} is deprecated on npm; choose a new version"
    return None


def check_external_dependencies(packages, metadata, lookup):
    selected = {p["name"] for p in packages}
    local = {p["name"]: p for p in metadata["packages"]}
    for package in packages:
        for dep in package["dependencies"]:
            if (not dep.get("path") or dep["name"] in selected
                    or (dep.get("kind") == "dev" and dep.get("req") == "*")):
                continue
            expected = local[dep["name"]]["version"]
            entry = lookup(dep["name"]).get(expected)
            if not entry or entry.get("yanked"):
                raise ValueError(f"{package['name']} needs omitted dependency {dep['name']} "
                                 f"{expected}; include it in the coordinated release")


def wait_for_version(name, version, timeout, npm=False, integrity=None):
    """Wait for the exact version; for npm, with `integrity`, also check that
    the registry serves exactly that tarball."""
    deadline = time.monotonic() + timeout
    while True:
        entry = (npm_versions if npm else registry_versions)(name).get(version)
        if entry:
            if entry.get("yanked"):
                raise RuntimeError(f"{name} {version} is yanked")
            refusal = npm_refusal(f"{name} {version}", entry)
            if refusal:
                raise RuntimeError(refusal)
            if integrity is not None:
                check_integrity(f"{name} {version}", entry, integrity)
            return
        if time.monotonic() >= deadline:
            raise RuntimeError(f"registry did not expose {name} {version}; rerun preflight before retrying")
        time.sleep(min(5, max(0, deadline - time.monotonic())))


def verify_source(head):
    if run("git", "rev-parse", "HEAD", capture=True).strip() != head:
        raise ValueError("HEAD changed during release verification")
    if run("git", "status", "--porcelain", capture=True).strip():
        raise ValueError("working tree changed during release verification")


def publish_once(name):
    command = ("cargo", "publish", "--locked", "-p", name)
    output = deque(maxlen=200)
    with subprocess.Popen(command, cwd=ROOT, text=True, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT) as process:
        for line in process.stdout:
            print(line, end="", flush=True)
            output.append(line)
        code = process.wait()
    if code:
        raise subprocess.CalledProcessError(code, command, output="".join(output))


def rate_limit_delay(output):
    # Cargo exposes the registry's retry date in its error text, not headers.
    # Retry only an explicit HTTP rejection with a recognized UTC date.
    if not re.search(r"status 429\b", output):
        return None
    match = re.search(r"Please try again after ([A-Za-z]{3}, \d{1,2} "
                      r"[A-Za-z]{3} \d{4} \d{2}:\d{2}:\d{2} GMT)", output)
    if not match:
        return None
    try:
        retry_at = parsedate_to_datetime(match[1]).timestamp()
    except (ValueError, OverflowError):
        return None
    return max(1, retry_at - time.time() + 2)


def publish_with_retry(name, head):
    for attempt in range(4):
        verify_source(head)
        try:
            publish_once(name)
            return
        except subprocess.CalledProcessError as error:
            delay = rate_limit_delay(error.output or "")
            if delay is None or delay > 3600 or attempt == 3:
                raise
            deadline = time.monotonic() + delay
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                print(f"Rate limited: retrying {name} in {remaining:.0f}s "
                      f"(retry {attempt + 1}/3; Ctrl-C to stop).", flush=True)
                time.sleep(min(30, remaining))


def npm_require_login():
    """The user's own npm login; the driver never handles credentials."""
    try:
        user = run("npm", "whoami", "--registry", f"{NPM_REGISTRY}/", capture=True).strip()
    except (subprocess.CalledProcessError, OSError) as error:
        raise ValueError("npm is not logged in (`npm whoami` failed); log in to npm "
                         "yourself, then rerun. Nothing was published.") from error
    if not user:
        raise ValueError("npm whoami answered no user; nothing was published")
    print(f"npm publishes as {user}", flush=True)


def npm_publish(tarball, dry_run):
    """Publish exactly the tarball the package check built and tested. Runs in
    the tarball's directory, so no project's npm configuration applies, and
    to the registry preflight read, whatever the user's configuration names."""
    command = ["npm", "publish", str(tarball), "--access", "public",
               "--registry", f"{NPM_REGISTRY}/"]
    if dry_run:
        command.append("--dry-run")
    subprocess.run(command, cwd=Path(tarball).parent, check=True, text=True)


def build_npm_tarball(npm, out, gates):
    """Run the release gates (or, with them skipped, only the npm package check)
    and keep the tarball the package check tested."""
    env = {"BROWSER_PACKAGE_OUT": str(out), "BROWSER_PACKAGE_DIR": str(NPM_MANIFEST.parent)}
    if gates:
        run(str(ROOT / "scripts/check-release.sh"), env=env)
    else:
        run(str(ROOT / "scripts/check-browser-package.sh"), env=env)
    tarball = Path(out) / f"{npm['name']}-{npm['version']}.tgz"
    if not tarball.is_file():
        raise RuntimeError(f"the package check left no {tarball.name} to publish")
    return tarball


def release_status(packages, lookup, npm=None, npm_lookup=None):
    """Registry evidence, not a tag or a claim inferred from an earlier release."""
    versions = {}
    for package in packages:
        entry = lookup(package["name"]).get(package["version"])
        versions[package["name"]] = {
            "version": package["version"], "registry": "crates.io",
            "status": "unpublished" if entry is None else ("yanked" if entry.get("yanked") else "published"),
        }
    if npm:
        entry = npm_lookup(npm["name"]).get(npm["version"])
        versions[npm["name"]] = {
            "version": npm["version"], "registry": "npm",
            "status": "unpublished" if entry is None else "removed" if entry.get("removed")
            else "deprecated" if entry.get("deprecated") else "published",
        }
    return {"verified_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "sources": {"crates.io": "https://index.crates.io", "npm": NPM_REGISTRY},
            "packages": versions}


def write_release_status(packages, npm=None):
    status = release_status(packages, registry_versions, npm, npm_versions)
    (ROOT / "docs/release-status.json").write_text(json.dumps(status, indent=2) + "\n")
    lines = ["# Registry release status", "", "Generated by `scripts/release.py --status`. This records publication only;",
             "validation and specification support are documented separately.", "",
             "Verified at " + status["verified_at_utc"] + ".", "",
             "| Package | Version | Registry | Registry status |", "| --- | --- | --- | --- |"]
    for name, entry in status["packages"].items():
        lines.append(f"| {name} | {entry['version']} | {entry['registry']} | {entry['status']} |")
    (ROOT / "docs/release-status.md").write_text("\n".join(lines) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--status", action="store_true", help="verify registry status and regenerate the documentation record; no publishing")
    modes.add_argument("--plan", action="store_true", help="print local plan without network or mutation")
    modes.add_argument("--dry-run", action="store_true", help="verify registry and actual archives; no publishing or tags")
    parser.add_argument("--crate", action="append", default=[], metavar="PACKAGE",
                        help="select a crate, or the npm package by its name (repeatable)")
    parser.add_argument("--exclude", action="append", default=[], metavar="PACKAGE",
                        help="leave out a crate or the npm package (repeatable)")
    parser.add_argument("--skip-gates", action="store_true", help="use only after gates passed for this exact tree")
    parser.add_argument("--propagation-delay", type=int, default=120,
                        help="maximum seconds to wait for each published version (default 120)")
    args = parser.parse_args()
    if args.propagation_delay < 1:
        parser.error("--propagation-delay must be positive")
    metadata = json.loads(run("cargo", "metadata", "--locked", "--offline", "--no-deps",
                              "--format-version=1", capture=True))
    packages, npm = plan(metadata, args.crate, args.exclude, npm_package())
    if npm:
        check_npm_version(npm, metadata)
    for package in packages + ([npm] if npm else []):
        print(f"{package['name']} {package['version']}", flush=True)
    if args.plan:
        return
    if args.status:
        write_release_status(packages, npm)
        return
    if not args.dry_run:
        if run("git", "status", "--porcelain", capture=True).strip():
            raise ValueError("publishing requires a clean working tree")
        if run("git", "branch", "--show-current", capture=True).strip() != "main":
            raise ValueError("publishing requires main")
    head = run("git", "rev-parse", "HEAD", capture=True).strip()
    cache = {}

    def lookup(name):
        if name not in cache:
            cache[name] = registry_versions(name)
        return cache[name]

    def release_tag(package, anywhere=False):
        """The release tag, and whether it already exists (at HEAD, unless anywhere)."""
        tag = f"{package['name']}/v{package['version']}"
        tagged = subprocess.run(["git", "rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}"],
                                cwd=ROOT, text=True, capture_output=True)
        if tagged.returncode == 0 and tagged.stdout.strip() != head and not anywhere:
            raise ValueError(f"{tag} points to a different commit")
        return tag, tagged.returncode == 0

    check_external_dependencies(packages, metadata, lookup)
    pending = []
    for package in packages:
        name, version = package["name"], package["version"]
        entry = lookup(name).get(version)
        if entry:
            if entry.get("yanked"):
                raise ValueError(f"{name} {version} is yanked; choose a new version")
            print(f"Already published: {name} {version}; skipping (tag is not publication evidence)",
                  flush=True)
            continue
        pending.append((package, *release_tag(package)))
    # (tag, tag exists, the registry's entry when already published) or None.
    npm_pending = None
    if npm:
        label = f"{npm['name']} {npm['version']}"
        entry = npm_versions(npm["name"]).get(npm["version"])
        if entry:
            refusal = npm_refusal(label, entry)
            if refusal:
                raise ValueError(refusal)
            tag, tag_exists = release_tag(npm, anywhere=True)
            if tag_exists:
                print(f"Already published on npm and tagged: {label}; skipping", flush=True)
            else:
                # npm gives byte-exact evidence: tag only if the registry's
                # tarball is the one built and tested at this commit.
                print(f"Already published on npm: {label}, untagged; checking that the registry's "
                      "tarball is this commit's before tagging it", flush=True)
                npm_pending = (tag, False, entry)
        else:
            npm_pending = (*release_tag(npm), None)
    published = npm_pending[2] if npm_pending else None
    if npm_pending and not published and not args.dry_run:
        npm_require_login()  # early, before the gates; again just before the upload
    with tempfile.TemporaryDirectory(prefix="featherweight-npm-") as out:
        tarball = integrity = None
        if npm_pending:
            # The gates' package check builds and tests the tarball published
            # below; with the gates skipped, that check alone still runs.
            tarball = build_npm_tarball(npm, out, gates=not args.skip_gates)
            integrity = sri_sha512(tarball)
            print(f"{npm['name']} {npm['version']} tarball integrity {integrity}", flush=True)
            if published:
                check_integrity(f"{npm['name']} {npm['version']}", published, integrity)
        elif not args.skip_gates:
            run(str(ROOT / "scripts/check-release.sh"))
        if args.dry_run:
            if tarball and not published:
                npm_publish(tarball, dry_run=True)
            print("Dry run complete: registry checked and release gates passed. Nothing published or tagged."
                  if not args.skip_gates else "Registry preflight complete; gates explicitly skipped. "
                  "Nothing published or tagged.", flush=True)
            return
        verify_source(head)
        for package, tag, tag_exists in pending:
            # Cargo validates dependency availability and verifies the package again.
            publish_with_retry(package["name"], head)
            wait_for_version(package["name"], package["version"], args.propagation_delay)
            if not tag_exists:
                run("git", "tag", "-a", tag, "-m", f"{package['name']} v{package['version']}")
            print(f"Published and verified {tag}; push this tag after reviewing the release.", flush=True)
        if npm_pending:
            # Every crate has succeeded (a failure above aborts the release).
            tag, tag_exists, _ = npm_pending
            verify_source(head)
            if not published:
                npm_require_login()  # a login can expire during the gates and crates
                npm_publish(tarball, dry_run=False)
                wait_for_version(npm["name"], npm["version"], args.propagation_delay, npm=True,
                                 integrity=integrity)
            if not tag_exists:
                run("git", "tag", "-a", tag, "-m", f"{npm['name']} v{npm['version']} (npm)")
            print(f"Published and verified {tag} on npm ({integrity}); push this tag after "
                  "reviewing the release.", flush=True)
    write_release_status(packages, npm)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"Release aborted: {error}", file=sys.stderr)
        sys.exit(1)
