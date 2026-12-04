"""Regression tests for release selection and fail-closed registry checks."""
import base64
import contextlib
import hashlib
import io
import json
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import patch
import urllib.error
import release

NPM = "featherweight-browser-host"


def package(name, publish=None, dependencies=()):
    return dict(id=name, name=name, version="0.2.0", publish=publish,
                dependencies=list(dependencies))


def metadata(*packages):
    return dict(workspace_members=[p["id"] for p in packages], packages=list(packages))


def npm_package(version="0.2.0"):
    return dict(name=NPM, version=version, registry="npm")


TARBALL = b"the tested tarball"
INTEGRITY = "sha512-" + base64.b64encode(hashlib.sha512(TARBALL).digest()).decode()
OTHER_INTEGRITY = "sha512-" + base64.b64encode(hashlib.sha512(b"other bytes").digest()).decode()


def npm_entry(integrity=INTEGRITY, deprecated=False, removed=False):
    return {"deprecated": deprecated, "removed": removed, "integrity": integrity}


def packument(versions=(), deprecated=(), removed=()):
    """An npm registry document, as https://registry.npmjs.org/<name> answers."""
    time = {"created": "2026-01-01T00:00:00Z", "modified": "2026-01-02T00:00:00Z"}
    time.update({v: "2026-01-01T00:00:00Z" for v in [*versions, *removed]})
    return {"name": NPM, "time": time, "versions": {
        v: dict(name=NPM, version=v, dist={"integrity": f"sha512-{v}"},
                **({"deprecated": "use a later one"} if v in deprecated else {}))
        for v in versions}}


class Registry:
    """A fake urlopen answering one JSON document, recording the URLs asked."""

    def __init__(self, document):
        self.body = document if isinstance(document, bytes) else json.dumps(document).encode()
        self.urls = []

    def __call__(self, request, timeout):
        self.urls.append(request.full_url)
        return contextlib.closing(io.BytesIO(self.body))


class Release:
    """Runs release.main() offline with fakes, recording what it does in order."""

    def __init__(self, argv, crates=None, npm_entry=None, logged_in=True, crate_fails=False,
                 npm_version="0.2.0", tagged=False, published_integrity=INTEGRITY,
                 head_moves_after_crates=False):
        self.argv, self.events, self.envs = argv, [], {}
        self.crates = crates if crates is not None else [package("runtime-crate")]
        self.data = metadata(*self.crates)
        self.data["packages"].append(dict(package(release.NPM_VERSION_CRATE, publish=[]),
                                          id="unlisted"))
        self.npm_entry, self.logged_in, self.crate_fails = npm_entry, logged_in, crate_fails
        self.npm, self.tagged = npm_package(npm_version), tagged
        self.published_integrity = published_integrity
        self.head_moves_after_crates = head_moves_after_crates

    def command(self, *args, capture=False, env=None):
        if args[:2] == ("cargo", "metadata"):
            return json.dumps(self.data)
        if args[:2] == ("git", "rev-parse"):
            moved = self.head_moves_after_crates and any(
                isinstance(e, tuple) and e[0] == "crate" for e in self.events)
            return "def" if moved else "abc"
        if args[:3] == ("git", "branch", "--show-current"):
            return "main"
        if args[:2] == ("npm", "whoami"):
            self.events.append("whoami")
            self.whoami_args = args
            if not self.logged_in:
                raise release.subprocess.CalledProcessError(1, args)
            return "releaser\n"
        if args[0].endswith((".sh",)):
            name = Path(args[0]).name
            self.events.append(name)
            self.envs[name] = env
            if env and "BROWSER_PACKAGE_OUT" in env:
                (Path(env["BROWSER_PACKAGE_OUT"]) / f"{NPM}-{self.npm['version']}.tgz").write_bytes(TARBALL)
            return ""
        if args[:2] == ("git", "tag"):
            self.events.append(("tag", args[3]))
        return ""

    def publish_crate(self, name, head):
        if self.crate_fails:
            raise release.subprocess.CalledProcessError(101, ["cargo", "publish"])
        self.events.append(("crate", name))

    def npm_publish(self, tarball, dry_run):
        self.assert_tarball = Path(tarball).name
        self.events.append(("npm publish", "dry-run" if dry_run else "publish"))

    def npm_versions(self, name):
        self.events.append("npm view")
        published = any(e == ("npm publish", "publish") for e in self.events)
        entry = self.npm_entry or (npm_entry(self.published_integrity) if published else None)
        return {self.npm["version"]: entry} if entry else {}

    def __call__(self):
        out = io.StringIO()
        with patch("sys.argv", ["release.py", *self.argv]), \
                patch("release.run", side_effect=self.command), \
                patch("release.npm_package", return_value=self.npm), \
                patch("release.registry_versions",
                      side_effect=lambda name: {"0.2.0": {"yanked": False}}
                      if ("crate", name) in self.events else {}), \
                patch("release.npm_versions", side_effect=self.npm_versions), \
                patch("release.publish_with_retry", side_effect=self.publish_crate), \
                patch("release.npm_publish", side_effect=self.npm_publish), \
                patch("release.write_release_status") as status, \
                patch("release.time.sleep"), \
                patch("release.subprocess.run") as git, \
                contextlib.redirect_stdout(out):
            git.return_value.returncode = 0 if self.tagged else 1
            git.return_value.stdout = "abc\n"
            try:
                release.main()
            finally:
                self.output, self.status = out.getvalue(), status
        return self


class ReleaseTests(unittest.TestCase):
    def test_status_distinguishes_missing_published_and_yanked(self):
        packages = [package("absent"), package("live"), package("withdrawn")]
        version = packages[0]["version"]
        record = release.release_status(packages, lambda name: {} if name == "absent" else
                                        {version: {"yanked": name == "withdrawn"}})
        self.assertEqual([e["status"] for e in record["packages"].values()],
                         ["unpublished", "published", "yanked"])

    def test_status_records_the_npm_package(self):
        for entry, expected in [(None, "unpublished"),
                                ({"deprecated": False, "removed": False}, "published"),
                                ({"deprecated": True, "removed": False}, "deprecated"),
                                ({"deprecated": False, "removed": True}, "removed")]:
            with self.subTest(expected=expected):
                record = release.release_status(
                    [package("crate")], lambda _: {}, npm_package(),
                    lambda name: {"0.2.0": entry} if entry else {})
                self.assertEqual(list(record["packages"]), ["crate", NPM])
                self.assertEqual(record["packages"][NPM],
                                 {"version": "0.2.0", "registry": "npm", "status": expected})
                self.assertEqual(record["packages"]["crate"]["registry"], "crates.io")

    def test_publication_policy(self):
        data = metadata(package("default"), package("private", []),
                        package("explicit", ["crates-io"]), package("other", ["internal"]))
        self.assertEqual([p["name"] for p in release.plan(data)[0]], ["default", "explicit"])

    def test_order_including_dev_dependencies(self):
        a = package("a", dependencies=[dict(name="z", path="z", kind=None)])
        z = package("z")
        self.assertEqual([p["name"] for p in release.plan(metadata(a, z))[0]], ["z", "a"])
        z["dependencies"] = [dict(name="a", path="a", kind="dev")]
        with self.assertRaisesRegex(ValueError, "cycle"):
            release.plan(metadata(a, z))

    def test_filters_and_unknown_names(self):
        data = metadata(package("a"), package("b"))
        self.assertEqual([p["name"] for p in release.plan(data, only=["b"])[0]], ["b"])
        with self.assertRaisesRegex(ValueError, "unknown"):
            release.plan(data, only=["typo"])
        with self.assertRaisesRegex(ValueError, "no packages"):
            release.plan(data, exclude=["a", "b"])

    def test_npm_package_is_selected_by_name(self):
        data, npm = metadata(package("a")), npm_package()
        self.assertEqual(release.plan(data, npm=npm), ([data["packages"][0]], npm))
        self.assertEqual(release.plan(data, only=[NPM], npm=npm), ([], npm))
        self.assertEqual(release.plan(data, exclude=[NPM], npm=npm), ([data["packages"][0]], None))
        self.assertEqual(release.plan(data, only=["a"], npm=npm), ([data["packages"][0]], None))
        with self.assertRaisesRegex(ValueError, "no packages"):
            release.plan(data, exclude=["a", NPM], npm=npm)
        with self.assertRaisesRegex(ValueError, "unknown"):
            release.plan(data, only=[NPM])

    def test_plan_lists_npm_after_the_crates(self):
        a = package("a", dependencies=[dict(name="z", path="z", kind=None)])
        run = Release(["--plan"], crates=[a, package("z")])()
        self.assertEqual(run.output.splitlines(), ["z 0.2.0", "a 0.2.0", f"{NPM} 0.2.0"])
        self.assertEqual(run.events, [], "the plan is offline and read-only")

    def test_npm_version_must_be_the_workspace_version(self):
        with tempfile.TemporaryDirectory() as directory:
            manifest = Path(directory) / "package.json"
            manifest.write_text(json.dumps({"name": NPM, "version": "0.1.9"}))
            npm = release.npm_package(manifest)
        self.assertEqual(npm, npm_package("0.1.9"))
        data = metadata(dict(package(release.NPM_VERSION_CRATE)))
        release.check_npm_version(npm_package(), data)
        with self.assertRaisesRegex(ValueError, "package.json is 0.1.9"):
            release.check_npm_version(npm, data)
        with self.assertRaisesRegex(ValueError, "package.json is 0.1.9"):
            Release(["--plan"], npm_version="0.1.9")()
        # Excluded, its version is not the release's concern.
        run = Release(["--plan", "--exclude", NPM], npm_version="0.1.9")()
        self.assertEqual(run.output.splitlines(), ["runtime-crate 0.2.0"])

    def test_private_dependency_rejected(self):
        data = metadata(package("a", dependencies=[dict(name="b", path="b", kind=None)]),
                        package("b", []))
        with self.assertRaisesRegex(ValueError, "nonpublishable"):
            release.plan(data)

    def test_only_404_means_missing(self):
        for status in [403, 429, 500]:
            with self.subTest(status=status), patch("release.urllib.request.urlopen",
                    side_effect=urllib.error.HTTPError("url", status, "failure", {}, None)):
                with self.assertRaisesRegex(RuntimeError, "registry lookup failed"):
                    release.registry_versions("structfs")
        with patch("release.urllib.request.urlopen",
                   side_effect=urllib.error.HTTPError("url", 404, "missing", {}, None)):
            self.assertEqual(release.registry_versions("new-crate"), {})

    def test_npm_preflight_only_404_means_missing(self):
        for error in [urllib.error.HTTPError("url", 403, "failure", {}, None),
                      urllib.error.HTTPError("url", 500, "failure", {}, None),
                      urllib.error.URLError("offline")]:
            with self.subTest(error=error), patch("release.urllib.request.urlopen",
                                                  side_effect=error):
                with self.assertRaisesRegex(RuntimeError, "npm registry lookup failed"):
                    release.npm_versions(NPM)
        with patch("release.urllib.request.urlopen",
                   side_effect=urllib.error.HTTPError("url", 404, "missing", {}, None)):
            self.assertEqual(release.npm_versions(NPM), {})
        with patch("release.urllib.request.urlopen", side_effect=Registry(b"<html>")):
            with self.assertRaisesRegex(RuntimeError, "npm registry lookup failed"):
                release.npm_versions(NPM)
        document = packument(versions=["0.1.0", "0.2.0"], deprecated=["0.1.0"], removed=["0.1.5"])
        with patch("release.urllib.request.urlopen", side_effect=Registry(document)):
            self.assertEqual(release.npm_versions(NPM), {
                "0.1.0": npm_entry("sha512-0.1.0", deprecated=True),
                "0.2.0": npm_entry("sha512-0.2.0"),
                "0.1.5": npm_entry(None, removed=True)})
        whole = {"name": NPM, "time": {"created": "x", "modified": "y",
                                       "unpublished": {"versions": ["0.2.0"]}}}
        with patch("release.urllib.request.urlopen", side_effect=Registry(whole)):
            self.assertEqual(release.npm_versions(NPM), {"0.2.0": npm_entry(None, removed=True)})

    def test_npm_lookup_bypasses_the_registry_cdn_cache(self):
        registry = Registry(packument(versions=["0.2.0"]))
        with patch("release.urllib.request.urlopen", side_effect=registry):
            release.npm_versions(NPM)
            release.npm_versions(NPM)
        first, second = registry.urls
        self.assertTrue(first.startswith(f"{release.NPM_REGISTRY}/{NPM}?_="), first)
        self.assertNotEqual(first, second, "each lookup is a distinct URL, never a cached one")

    def test_tarball_integrity_is_npm_dist_integrity(self):
        with tempfile.TemporaryDirectory() as directory:
            tarball = Path(directory) / "package.tgz"
            tarball.write_bytes(TARBALL)
            self.assertEqual(release.sri_sha512(tarball), INTEGRITY)
        release.check_integrity(NPM, npm_entry(), INTEGRITY)
        for registry in [OTHER_INTEGRITY, None]:
            with self.assertRaisesRegex(RuntimeError, "not the tarball built and tested"):
                release.check_integrity(NPM, npm_entry(registry), INTEGRITY)

    def test_omitted_dependencies_must_already_be_published(self):
        a = package("a", dependencies=[dict(name="b", path="b", req="^0.2.0")])
        data = metadata(a, package("b"))
        for entry in [{}, {"0.2.0": {"yanked": True}}]:
            with self.assertRaisesRegex(ValueError, "omitted dependency"):
                release.check_external_dependencies([a], data, lambda _: entry)
        release.check_external_dependencies([a], data,
                                            lambda _: {"0.2.0": {"yanked": False}})

    def test_dry_run_never_publishes_or_tags(self):
        run = Release(["--dry-run"])()
        self.assertEqual(run.events, ["npm view", "check-release.sh", ("npm publish", "dry-run")],
                         "and never asks npm for a login")
        self.assertIn(f"integrity {INTEGRITY}", run.output)
        self.assertEqual(run.assert_tarball, f"{NPM}-0.2.0.tgz")
        env = run.envs["check-release.sh"]
        self.assertEqual(env["BROWSER_PACKAGE_DIR"], str(release.NPM_MANIFEST.parent))
        self.assertFalse(Path(env["BROWSER_PACKAGE_OUT"]).exists(), "the tarball is temporary")
        run.status.assert_not_called()
        # Without the npm package: the gates alone, and no npm at all.
        run = Release(["--dry-run", "--exclude", NPM])()
        self.assertEqual(run.events, ["check-release.sh"])

    def test_skipped_gates_still_build_and_check_the_npm_tarball(self):
        run = Release(["--dry-run", "--skip-gates"])()
        self.assertEqual(run.events, ["npm view", "check-browser-package.sh",
                                      ("npm publish", "dry-run")])
        run = Release(["--dry-run", "--skip-gates", "--exclude", NPM])()
        self.assertEqual(run.events, [])

    def test_the_tarball_must_be_the_checked_one(self):
        run = Release(["--dry-run"])
        run.command = lambda *args, **kwargs: (json.dumps(run.data) if args[:2] == ("cargo", "metadata")
                                               else "abc" if args[:2] == ("git", "rev-parse") else "")
        with self.assertRaisesRegex(RuntimeError, "left no"):
            run()

    def test_publication_order_tags_and_status(self):
        run = Release([])()
        self.assertEqual(run.events, [
            "npm view", "whoami", "check-release.sh",
            ("crate", "runtime-crate"), ("tag", "runtime-crate/v0.2.0"),
            "whoami", ("npm publish", "publish"), "npm view", ("tag", f"{NPM}/v0.2.0")])
        self.assertEqual(run.assert_tarball, f"{NPM}-0.2.0.tgz")
        self.assertEqual(run.whoami_args[2:], ("--registry", f"{release.NPM_REGISTRY}/"))
        run.status.assert_called_once_with(run.crates, npm_package())

    def test_npm_waits_for_every_crate(self):
        with self.assertRaises(release.subprocess.CalledProcessError):
            run = Release([], crate_fails=True)
            run()
        self.assertNotIn(("npm publish", "publish"), run.events)

    def test_source_change_after_the_crates_blocks_the_npm_publish(self):
        run = Release([], head_moves_after_crates=True)
        with self.assertRaisesRegex(ValueError, "HEAD changed"):
            run()
        self.assertIn(("crate", "runtime-crate"), run.events)
        self.assertNotIn(("npm publish", "publish"), run.events)
        self.assertNotIn(("tag", f"{NPM}/v0.2.0"), run.events)

    def test_a_different_registry_tarball_fails_the_wait_and_is_not_tagged(self):
        run = Release([], published_integrity=OTHER_INTEGRITY)
        with self.assertRaisesRegex(RuntimeError, "not the tarball built and tested"):
            run()
        self.assertIn(("npm publish", "publish"), run.events)
        self.assertNotIn(("tag", f"{NPM}/v0.2.0"), run.events)

    def test_not_logged_in_refuses_before_publishing_anything(self):
        run = Release([], logged_in=False)
        with self.assertRaisesRegex(ValueError, "npm is not logged in"):
            run()
        self.assertEqual(run.events, ["npm view", "whoami"], "checked before the gates")
        with patch("release.run", side_effect=FileNotFoundError("npm")):
            with self.assertRaisesRegex(ValueError, "not logged in"):
                release.npm_require_login()
        with patch("release.run", return_value="\n"):
            with self.assertRaisesRegex(ValueError, "no user"):
                release.npm_require_login()

    def test_a_login_lost_during_the_crates_stops_before_the_npm_upload(self):
        run = Release([])
        answers = iter([True, False])
        original = run.command

        def command(*args, **kwargs):
            if args[:2] == ("npm", "whoami"):
                run.logged_in = next(answers)
            return original(*args, **kwargs)
        run.command = command
        with self.assertRaisesRegex(ValueError, "npm is not logged in"):
            run()
        self.assertEqual(run.events[-2:], [("tag", "runtime-crate/v0.2.0"), "whoami"])
        self.assertNotIn(("npm publish", "publish"), run.events)

    def test_published_and_tagged_npm_version_is_skipped(self):
        run = Release([], npm_entry=npm_entry(), tagged=True)()
        self.assertIn("Already published on npm and tagged", run.output)
        self.assertEqual(run.events, ["npm view", "check-release.sh", ("crate", "runtime-crate")])

    def test_published_untagged_npm_version_is_tagged_only_when_its_bytes_match(self):
        run = Release([], npm_entry=npm_entry())()
        self.assertEqual(run.events, ["npm view", "check-release.sh", ("crate", "runtime-crate"),
                                      ("tag", "runtime-crate/v0.2.0"), ("tag", f"{NPM}/v0.2.0")],
                         "verified against the rebuilt tarball, never published again")
        for argv in [[], ["--dry-run"]]:
            with self.subTest(argv=argv):
                run = Release(argv, npm_entry=npm_entry(OTHER_INTEGRITY))
                with self.assertRaisesRegex(RuntimeError, re.escape(
                        f"registry {OTHER_INTEGRITY}, local {INTEGRITY}")):
                    run()
                self.assertEqual(run.events, ["npm view", "check-release.sh"])
        run = Release(["--dry-run"], npm_entry=npm_entry())()
        self.assertEqual(run.events, ["npm view", "check-release.sh"])

    def test_deprecated_or_removed_npm_version_stops_the_release(self):
        for entry, message in [(npm_entry(deprecated=True), "deprecated"),
                               (npm_entry(None, removed=True), "cannot be reused")]:
            with self.subTest(message=message):
                run = Release([], npm_entry=entry)
                with self.assertRaisesRegex(ValueError, message):
                    run()
                self.assertEqual(run.events, ["npm view"])

    def test_npm_publish_command(self):
        with patch("release.subprocess.run") as command:
            release.npm_publish(Path("/stage/pkg-0.2.0.tgz"), dry_run=True)
            release.npm_publish(Path("/stage/pkg-0.2.0.tgz"), dry_run=False)
        dry, real = (call.args[0] for call in command.call_args_list)
        registry = ["--registry", f"{release.NPM_REGISTRY}/"]
        self.assertEqual(dry, ["npm", "publish", "/stage/pkg-0.2.0.tgz", "--access", "public",
                               *registry, "--dry-run"])
        self.assertEqual(real, ["npm", "publish", "/stage/pkg-0.2.0.tgz", "--access", "public",
                                *registry])
        self.assertEqual(command.call_args.kwargs["cwd"], Path("/stage"))

    def test_rate_limit_retry_date(self):
        message = ("status 429 Too Many Requests: Please try again after "
                   "Sun, 13 Sep 2026 04:10:31 GMT")
        retry_at = release.parsedate_to_datetime("Sun, 13 Sep 2026 04:10:31 GMT").timestamp()
        with patch("release.time.time", return_value=retry_at - 8):
            self.assertEqual(release.rate_limit_delay(message), 10)
            self.assertIsNone(release.rate_limit_delay(message.replace("429", "500")))
            self.assertIsNone(release.rate_limit_delay("status 429 without a retry date"))

    def test_publish_retries_only_recognized_rate_limits(self):
        error = release.subprocess.CalledProcessError(101, ["cargo", "publish"], output="limited")
        with patch("release.publish_once", side_effect=[error, None]) as publish, \
                patch("release.verify_source") as verify, \
                patch("release.rate_limit_delay", return_value=1), \
                patch("release.time.monotonic", side_effect=[0, 0, 1]), \
                patch("release.time.sleep") as sleep:
            release.publish_with_retry("example", "abc")
            self.assertEqual(publish.call_count, 2)
            self.assertEqual(verify.call_count, 2)
            sleep.assert_called_once_with(1)
        for delay in [None, 3601]:
            with patch("release.publish_once", side_effect=error) as publish, \
                    patch("release.verify_source"), \
                    patch("release.rate_limit_delay", return_value=delay), \
                    patch("release.time.sleep") as sleep:
                with self.assertRaises(release.subprocess.CalledProcessError):
                    release.publish_with_retry("example", "abc")
                self.assertEqual(publish.call_count, 1)
                sleep.assert_not_called()

    def test_publish_retry_exhaustion(self):
        error = release.subprocess.CalledProcessError(101, ["cargo", "publish"], output="limited")
        with patch("release.publish_once", side_effect=error) as publish, \
                patch("release.verify_source"), \
                patch("release.rate_limit_delay", return_value=1), \
                patch("release.time.monotonic", side_effect=[0, 1, 0, 1, 0, 1]):
            with self.assertRaises(release.subprocess.CalledProcessError):
                release.publish_with_retry("example", "abc")
            self.assertEqual(publish.call_count, 4)

    def test_changed_source_prevents_retry(self):
        error = release.subprocess.CalledProcessError(101, ["cargo", "publish"], output="limited")
        with patch("release.publish_once", side_effect=error) as publish, \
                patch("release.verify_source", side_effect=[None, ValueError("HEAD changed")]), \
                patch("release.rate_limit_delay", return_value=1), \
                patch("release.time.monotonic", side_effect=[0, 1]):
            with self.assertRaisesRegex(ValueError, "HEAD changed"):
                release.publish_with_retry("example", "abc")
            self.assertEqual(publish.call_count, 1)

    def test_registry_polling(self):
        with patch("release.registry_versions", side_effect=[{}, {"0.2.0": {"yanked": False}}]), \
                patch("release.time.sleep"):
            release.wait_for_version("example", "0.2.0", 30)
        with patch("release.registry_versions", return_value={"0.2.0": {"yanked": True}}):
            with self.assertRaisesRegex(RuntimeError, "yanked"):
                release.wait_for_version("example", "0.2.0", 30)

    def test_npm_visibility_wait(self):
        visible = {"0.2.0": npm_entry()}
        with patch("release.npm_versions", side_effect=[{}, {}, visible]) as lookup, \
                patch("release.registry_versions") as crates, \
                patch("release.time.sleep") as sleep:
            release.wait_for_version(NPM, "0.2.0", 30, npm=True, integrity=INTEGRITY)
        self.assertEqual(lookup.call_count, 3)
        self.assertEqual(sleep.call_count, 2)
        crates.assert_not_called()
        with patch("release.npm_versions", return_value={}), \
                patch("release.time.monotonic", side_effect=[0, 0, 0, 31]), \
                patch("release.time.sleep"):
            with self.assertRaisesRegex(RuntimeError, "did not expose"):
                release.wait_for_version(NPM, "0.2.0", 30, npm=True)
        with patch("release.npm_versions", return_value={"0.2.0": npm_entry(None, removed=True)}):
            with self.assertRaisesRegex(RuntimeError, "cannot be reused"):
                release.wait_for_version(NPM, "0.2.0", 30, npm=True)
        with patch("release.npm_versions", return_value={"0.2.0": npm_entry(OTHER_INTEGRITY)}):
            with self.assertRaisesRegex(RuntimeError, "not the tarball built and tested"):
                release.wait_for_version(NPM, "0.2.0", 30, npm=True, integrity=INTEGRITY)


if __name__ == "__main__":
    unittest.main()
