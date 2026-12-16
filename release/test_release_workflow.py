import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
import textwrap
import unittest


WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"


def workflow_step(name, workflow="release.yml"):
    """Run the actual workflow's shell gate without invoking release tooling."""
    workflow = (WORKFLOWS / workflow).read_text()
    match = re.search(
        rf"^      - name: {re.escape(name)}\n(.*?)(?=^      - |\Z)",
        workflow, re.MULTILINE | re.DOTALL,
    )
    if match is None:
        raise AssertionError(f"missing release gate: {name}")
    run = re.search(r"^        run: \|\n((?:^          .*\n|^\n)+)",
                    match[1], re.MULTILINE)
    if run is None:
        raise AssertionError(f"missing shell script for {name}")
    return textwrap.dedent(run[1])


class TriggerTest(unittest.TestCase):
    def test_only_the_secretless_request_runs_from_a_tag(self):
        # A tag push or release runs the workflow file at the tag; only a
        # workflow_run starts from main's definition.
        def triggers(name):
            text = (WORKFLOWS / name).read_text()
            block = re.search(r"^on:\n((?:^  .*\n)+)", text, re.MULTILINE)
            return text, re.findall(r"^  (\w+):", block[1], re.MULTILINE)
        request, on = triggers("release-request.yml")
        self.assertEqual(on, ["push", "release"])
        self.assertIn("permissions: {}", request)
        self.assertNotIn("secrets.", request)
        self.assertNotIn("uses:", request)
        for name, event in [("release.yml", "push"), ("publish-homebrew.yml", "release")]:
            with self.subTest(workflow=name):
                text, on = triggers(name)
                self.assertEqual(on, ["workflow_run"])
                self.assertIn('workflows: ["Release request"]', text)
                self.assertIn(f"github.event.workflow_run.event == '{event}'", text)
                self.assertIn("github.event.workflow_run.conclusion == 'success'", text)


class LinuxBuildTest(unittest.TestCase):
    def test_a_release_needs_a_green_test_run_of_its_commit(self):
        text = (WORKFLOWS / "release.yml").read_text()
        resolve = re.search(r"^  resolve:\n(.*?)(?=^  \w+:\n)", text, re.MULTILINE | re.DOTALL)[1]
        self.assertIn("      actions: read\n", resolve)
        steps = re.findall(r"^      - name: (.+)$", resolve, re.MULTILINE)
        self.assertEqual(steps[-2:], ["Resolve approved release", "Require a green test run"])
        self.assertIn('        run: python3 release/green_gate.py "$GITHUB_REPOSITORY" "$RELEASE_COMMIT"\n',
                      resolve)

    def test_static_linux_builds_join_the_draft_the_package_job_made(self):
        workflow = (WORKFLOWS / "release.yml").read_text()
        job = workflow[workflow.index("\n  linux:\n"):workflow.index("\n  mac:\n")]
        self.assertIn("needs: [resolve, package]", job)
        for runner, arch in [("ubuntu-24.04", "x86_64"), ("ubuntu-24.04-arm", "aarch64")]:
            self.assertIn(f"- runner: {runner}\n            arch: {arch}", job)
        self.assertIn('target="${ARCH}-unknown-linux-musl"', job)
        self.assertIn('gh release upload "$RELEASE_TAG"', job)
        # Nothing is signed: no Apple secret reaches any job.
        self.assertNotIn("secrets.APP", workflow)

    def test_each_sonny_tarball_carries_its_attestation_beside_it(self):
        # Sonny checks a release against this bundle before taking it, with
        # no GitHub CLI: the file the attest step wrote, uploaded by name.
        workflow = (WORKFLOWS / "release.yml").read_text()
        for job_name, os_name, end in [("linux", "linux", "\n  mac:\n"), ("mac", "darwin", None)]:
            start = workflow.index(f"\n  {job_name}:\n")
            job = workflow[start:workflow.index(end) if end else len(workflow)]
            attest = job.index("uses: actions/attest-build-provenance@")
            self.assertIn("id: attest", job[job.rindex("- name:", 0, attest):attest])
            self.assertIn("BUNDLE: ${{ steps.attest.outputs.bundle-path }}", job)
            self.assertIn('cp "$BUNDLE" "$tarball.sigstore.json"', job)
            upload = job[job.index('gh release upload "$RELEASE_TAG"'):]
            self.assertIn(f"dist/sonny-*-{os_name}-*.tar.gz.sigstore.json", upload)
            self.assertLess(attest, job.index('cp "$BUNDLE"'))

    def test_mac_builds_join_the_draft_laid_out_as_the_linux_ones(self):
        workflow = (WORKFLOWS / "release.yml").read_text()
        job = workflow[workflow.index("\n  mac:\n"):]
        self.assertIn("needs: [resolve, package]", job)
        for arch in ("aarch64", "x86_64"):
            self.assertIn(f"- arch: {arch}", job)
        self.assertIn('target="${ARCH}-apple-darwin"', job)
        # install.sh and sonny upgrade find it by this name and layout.
        self.assertIn('name="sonny-${version}-darwin-${ARCH}"', job)
        for laid in ('"$stage/bin/sonny"', '"$stage/bin/sonny-voice"', '"$stage/libexec/agent"',
                     'install -m 755 release/store_down.py release/store_lift_yields.py "$stage/libexec/"'):
            self.assertIn(laid, job)
        self.assertIn('shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256"', job)
        self.assertIn("subject-path: dist/sonny-*-darwin-*.tar.gz", job)
        self.assertIn('gh release upload "$RELEASE_TAG" dist/sonny-*-darwin-*.tar.gz', job)
        stamp = 'run: python3 release/stamp_version.py "${RELEASE_TAG#v}"'
        self.assertEqual(job.count(stamp), 1)
        self.assertLess(job.index(stamp), job.index("cargo build"))


class StoreDownShipsTest(unittest.TestCase):
    """The way back to an older release's store goes with every release,
    beside the daemon, and runs from where it is installed."""

    SCRIPTS = ("store_down.py", "store_lift_yields.py")

    def test_the_linux_tarball_carries_it_and_runs_it(self):
        step = workflow_step("Package Sonny for Linux and verify it")
        self.assertIn('install -m 755 release/store_down.py release/store_lift_yields.py "$stage/libexec/"\n',
                      step)
        self.assertIn('"$stage/libexec/store_down.py" --help | grep -F "store_down.py STORE SCHEMA" > /dev/null\n',
                      step)
        # Packed after it ran, with nothing it left behind.
        self.assertLess(step.index('store_down.py" --help'), step.index('tar -C "$RUNNER_TEMP"'))

    def test_it_is_executable_and_runs_from_its_installed_folder(self):
        release = Path(__file__).resolve().parent
        for script in self.SCRIPTS:
            with self.subTest(script=script):
                self.assertTrue(os.access(release / script, os.X_OK))
                self.assertEqual((release / script).read_text().splitlines()[0], "#!/usr/bin/env python3")
        with tempfile.TemporaryDirectory() as temp:
            libexec = Path(temp) / "opt/sonny-1.2.3-linux-x86_64/libexec"
            libexec.mkdir(parents=True)
            subprocess.run(["install", "-m", "755", *(release / script for script in self.SCRIPTS),
                            f"{libexec}/"], check=True)
            store = Path(temp) / "state.sqlite"
            conn = sqlite3.connect(store)
            conn.executescript("CREATE TABLE bots(name TEXT, profile TEXT); PRAGMA user_version=110;")
            conn.close()
            # From another folder, with nothing on Python's path: it finds
            # its helper beside it, and leaves that folder as it was.
            env = {key: value for key, value in os.environ.items() if not key.startswith("PYTHON")}
            run = lambda *args: subprocess.run([libexec / "store_down.py", *args], cwd=temp, env=env,
                                               capture_output=True, text=True, check=True).stdout
            self.assertIn("store_down.py STORE SCHEMA [--dry-run]", run("--help"))
            self.assertEqual(json.loads(run(str(store), "109", "--dry-run")),
                             {"store": str(store.resolve()), "from": 110, "schema": 109, "dry_run": True})
            self.assertEqual(sorted(path.name for path in libexec.iterdir()), sorted(self.SCRIPTS))


class VoiceHelperShipsTest(unittest.TestCase):
    def test_the_linux_tarball_carries_a_glibc_helper_beside_sonny(self):
        build = workflow_step("Build the voice helper for Linux")
        self.assertIn("bash .github/scripts/voice-gnu-build.sh", build)
        step = workflow_step("Package Sonny for Linux and verify it")
        self.assertIn('cp "$RUNNER_TEMP/sonny-voice" "$stage/bin/sonny-voice"\n', step)
        self.assertIn('test "$("$stage/bin/sonny-voice" --version)" = "sonny-voice ${version}"\n', step)
        self.assertLess(step.index('sonny-voice" --version'), step.index('tar -C "$RUNNER_TEMP"'))
        # Pull requests build it the same way.
        tests = (WORKFLOWS / "test.yml").read_text()
        self.assertIn("bash .github/scripts/voice-gnu-build.sh", tests)


class StampTest(unittest.TestCase):
    def test_each_job_stamps_the_tags_version_before_it_tests_or_builds(self):
        workflow = (WORKFLOWS / "release.yml").read_text()
        package = workflow[workflow.index("\n  package:\n"):workflow.index("\n  linux:\n")]
        linux = workflow[workflow.index("\n  linux:\n"):workflow.index("\n  mac:\n")]
        stamp = 'run: python3 release/stamp_version.py "${RELEASE_TAG#v}"'
        for job, first in [(package, "cargo test"), (linux, "cargo build")]:
            self.assertEqual(job.count(stamp), 1)
            self.assertLess(job.index(stamp), job.index(first))
        # These tests check main's 0.0.0, so they run on the tree unstamped.
        self.assertLess(package.index("python3 -m unittest discover -s release"),
                        package.index(stamp))
        # The source archive is the stamped tree, so Homebrew's build from
        # it, without git, says the tag's version.
        self.assertIn('git archive --format=tar.gz --prefix="agent-${version}/" \\\n'
                      '            -o "dist/agent-${version}.tar.gz" "$tree"', package)
        resolve = workflow[:workflow.index("\n  package:\n")]
        self.assertNotIn("Cargo.toml", resolve)


class SourceFormulaTest(unittest.TestCase):
    def test_the_release_carries_its_source_and_all_formulas(self):
        release = (WORKFLOWS / "release.yml").read_text()
        self.assertIn('git archive --format=tar.gz --prefix="agent-${version}/"', release)
        for asset in ["dist/agent-*.tar.gz", "dist/agent-formula.rb", "dist/sonny-formula.rb",
                      "dist/sonny-mac-formula.rb"]:
            # Attested and on the draft.
            self.assertEqual(release.count(asset), 2, asset)
        publish = (WORKFLOWS / "publish-homebrew.yml").read_text()
        self.assertIn("--pattern agent-formula.rb", publish)
        self.assertIn("--pattern sonny-formula.rb", publish)
        self.assertIn("--pattern sonny-mac-formula.rb", publish)
        self.assertIn("sonny-mac-formula.rb", release.split("shasum -a 256 ", 1)[1].split(">", 1)[0])
        self.assertIn("for name in agent sonny sonny-mac; do", release)
        self.assertIn("brew test lydakis/agent/sonny-mac", publish)
        self.assertIn('"tap/Formula/$name.rb"', publish)
        # The daemon's formula reaches the tap before Sonny's, which needs it.
        terminal, app = publish.split("      - name: Verify optional Mac release")
        self.assertEqual(terminal.count("for name in agent sonny; do"), 3)
        self.assertNotIn("sonny-mac", terminal)
        self.assertIn("gh api --method PUT", terminal)
        self.assertIn("gh attestation verify sonny-mac-formula.rb", app)
        self.assertIn("brew test lydakis/agent/sonny-mac", app)
        self.assertIn("gh api --method PUT", app)
        self.assertLess(app.index("brew test"), app.index("gh api --method PUT"))
        self.assertIn("brew install --formula lydakis/agent/sonny", publish)


class ReleaseWorkflowTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.output = self.root / "outputs"
        self.git("init", "-b", "main")
        self.git("config", "user.name", "Release test")
        self.git("config", "user.email", "release-test@example.invalid")
        self.candidate = self.commit("1.0.0-rc.1")
        self.git("tag", "-a", "v1.0.0-rc.1", "-m", "Annotated release")
        self.approved = self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        self.main = self.commit("1.1.0")
        self.git("tag", "v1.1.0")
        self.git("update-ref", "refs/remotes/origin/main", self.main)
        self.git("switch", "-c", "unmerged")
        self.unmerged = self.commit("2.0.0")
        self.git("tag", "v2.0.0")
        self.git("switch", "main")

    def commit(self, version):
        for manifest, value in [("Cargo.toml", version), ("sonny/Cargo.toml", version)]:
            path = self.root / manifest
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f'[package]\nname = "x"\nversion = "{value}"\n\n[dependencies]\n')
        self.git("add", "-A")
        self.git("commit", "-m", f"Version {version}")
        return self.git("rev-parse", "HEAD")

    def git(self, *args):
        return subprocess.run(
            ["git", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false",
             "-c", "tag.gpgsign=false", "-C", str(self.root), *args],
            check=True, capture_output=True, text=True,
        ).stdout.strip()

    def gate(self, tag, *, commit=None, remote=False):
        env = {**os.environ, "RELEASE_TAG": tag,
               "GITHUB_OUTPUT": str(self.output)}
        if commit is None:
            script = workflow_step("Validate release tag")
            script += workflow_step("Resolve approved release")
        else:
            env["RELEASE_COMMIT"] = commit
            script = workflow_step("Verify release tag before publishing" if remote
                                   else "Verify release checkout")
        return subprocess.run(
            ["bash", "-e", "-u", "-o", "pipefail", "-c", script],
            cwd=self.root, env=env, capture_output=True, text=True,
        )

    def publish_gate(self, tag):
        env = {**os.environ, "RELEASE_TAG": tag, "GITHUB_OUTPUT": str(self.output)}
        script = workflow_step("Resolve approved release", "publish-homebrew.yml")
        return subprocess.run(
            ["bash", "-e", "-u", "-o", "pipefail", "-c", script],
            cwd=self.root, env=env, capture_output=True, text=True,
        )

    def test_publishing_resolves_a_stable_tag_on_main_before_running_its_code(self):
        result = self.publish_gate("v1.0.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.output.read_text(), f"tag=v1.0.0\ncommit={self.approved}\n")
        for tag in ["v2.0.0", "v1.0.0-rc.1", "v9.9.9", "main", "v1.0.0;touch injected"]:
            with self.subTest(tag=tag):
                self.output.unlink(missing_ok=True)
                self.assertNotEqual(self.publish_gate(tag).returncode, 0)
                self.assertFalse(self.output.exists())
                self.assertFalse((self.root / "injected").exists())

    def test_approved_lightweight_annotated_and_older_tags(self):
        for tag, commit in [("v1.0.0", self.approved),
                            ("v1.0.0-rc.1", self.candidate),
                            ("v1.1.0", self.main)]:
            with self.subTest(tag=tag):
                self.output.unlink(missing_ok=True)
                result = self.gate(tag)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.output.read_text(),
                                 f"tag={tag}\ncommit={commit}\n")

    def test_a_tag_on_main_needs_no_version_in_its_manifests(self):
        # Main says 0.0.0; the build stamps the tag's version (StampTest).
        self.commit("0.0.0")
        self.git("tag", "v1.2.0")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        result = self.gate("v1.2.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.output.read_text(),
                         f"tag=v1.2.0\ncommit={self.git('rev-parse', 'HEAD')}\n")

    def test_unmerged_or_missing_tag_cannot_publish_a_commit(self):
        for tag in ["v2.0.0", "v9.9.9"]:
            with self.subTest(tag=tag):
                result = self.gate(tag)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.output.exists())

    def test_merged_release_commit_is_approved(self):
        self.git("merge", "--no-ff", "-X", "theirs", "unmerged", "-m", "Reviewed merge")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        result = self.gate("v2.0.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.output.read_text(),
                         f"tag=v2.0.0\ncommit={self.unmerged}\n")

    def test_branch_with_same_name_cannot_replace_release_tag(self):
        self.git("branch", "v1.0.0", self.unmerged)
        result = self.gate("v1.0.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.output.read_text(),
                         f"tag=v1.0.0\ncommit={self.approved}\n")

    def test_malformed_or_executable_input_is_rejected(self):
        for tag in ["main", self.approved, "refs/tags/v1.0.0", "../v1.0.0",
                    "v1.0.0-..", "v1.0.0-$(touch injected)",
                    "v1.0.0;touch injected", "v1.0.0\ncommit=untrusted"]:
            with self.subTest(tag=tag):
                result = self.gate(tag)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.output.exists())
                self.assertFalse((self.root / "injected").exists())

    def test_tag_must_point_to_a_commit_and_main_must_exist(self):
        tree = self.git("rev-parse", "HEAD^{tree}")
        self.git("tag", "v3.0.0", tree)
        self.assertNotEqual(self.gate("v3.0.0").returncode, 0)
        self.git("update-ref", "-d", "refs/remotes/origin/main")
        self.assertNotEqual(self.gate("v1.0.0").returncode, 0)
        self.assertFalse(self.output.exists())

    def test_checkout_verifies_commit_and_selected_tag(self):
        for tag, commit in [("v1.0.0", self.approved), ("v1.0.0-rc.1", self.candidate)]:
            with self.subTest(tag=tag):
                self.git("checkout", "--detach", commit)
                result = self.gate(tag, commit=commit)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.git("checkout", "--detach", self.main)
                self.assertNotEqual(self.gate(tag, commit=commit).returncode, 0)

    def test_tag_moved_after_resolution_blocks_packaging(self):
        self.assertEqual(self.gate("v1.0.0").returncode, 0)
        self.git("checkout", "--detach", self.approved)
        for commit in [self.main, self.unmerged]:
            with self.subTest(commit=commit):
                self.git("tag", "-f", "v1.0.0", commit)
                result = self.gate("v1.0.0", commit=self.approved)
                self.assertNotEqual(result.returncode, 0)
        self.git("tag", "-d", "v1.0.0")
        self.assertNotEqual(self.gate("v1.0.0", commit=self.approved).returncode, 0)

    def test_remote_lightweight_and_annotated_tags_must_still_match(self):
        remote = self.root / "remote.git"
        self.git("clone", "--bare", str(self.root), str(remote))
        self.git("remote", "add", "origin", str(remote))
        for tag, commit in [("v1.0.0", self.approved), ("v1.0.0-rc.1", self.candidate)]:
            with self.subTest(tag=tag):
                result = self.gate(tag, commit=commit, remote=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                # Keep the checkout's tag unchanged, as during a long build.
                self.git("--git-dir", str(remote), "update-ref",
                         f"refs/tags/{tag}", self.main)
                result = self.gate(tag, commit=commit, remote=True)
                self.assertNotEqual(result.returncode, 0)
                self.git("--git-dir", str(remote), "update-ref", "-d",
                         f"refs/tags/{tag}")
                result = self.gate(tag, commit=commit, remote=True)
                self.assertNotEqual(result.returncode, 0)


if __name__ == "__main__":
    unittest.main()
