import base64
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

import homebrew_formula
from homebrew_formula import render_formula
from prepare_homebrew_update import prepare_update


class HomebrewUpdateTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.assets = self.root / "assets"
        self.assets.mkdir()
        self.current = self.root / "tap" / "Formula" / "agent.rb"
        self.metadata = self.root / "release.json"
        self.release = {
            "tag_name": "v0.2.0", "draft": False, "prerelease": False,
            "published_at": "2026-09-05T00:00:00Z",
        }
        self.archive = self.assets / "agent-0.2.0.tar.gz"
        self.archive.write_bytes(b"source")
        self.formula = render_formula("agent", "0.2.0", self.archive).encode()
        self.published = self.assets / "agent-formula.rb"
        self.published.write_bytes(self.formula)
        self.commit = "a" * 40
        (self.assets / "source-commit.txt").write_text(self.commit + "\n")
        self.write_checksums()

    def write_checksums(self):
        (self.assets / "checksums.txt").write_text("".join(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
            for path in [self.archive, self.published,
                         self.assets / "source-commit.txt"]
        ))

    def prepare(self, tag="v0.2.0"):
        self.metadata.write_text(json.dumps(self.release))
        return prepare_update(tag, self.metadata, self.assets, self.current,
                              commit=self.commit, kind="agent")

    def test_first_publication_and_upgrade_request(self):
        request = self.prepare()
        self.assertEqual(base64.b64decode(request["content"]), self.formula)
        self.assertEqual(request["branch"], "main")
        self.assertNotIn("sha", request)
        self.assertEqual(self.current.read_bytes(), self.formula)

        old = self.formula.replace(b'0.2.0', b'0.1.0')
        self.current.write_bytes(old)
        request = self.prepare()
        self.assertEqual(request["sha"], hashlib.sha1(
            b"blob " + str(len(old)).encode() + b"\0" + old
        ).hexdigest())
        self.assertEqual(self.current.read_bytes(), self.formula)

    def test_rerun_and_older_release_do_not_write(self):
        self.prepare()
        self.assertIsNone(self.prepare())
        newer = self.formula.replace(b'0.2.0', b'0.10.0')
        self.current.write_bytes(newer)
        self.assertIsNone(self.prepare())
        self.assertEqual(self.current.read_bytes(), newer)

    def test_same_version_cannot_replace_a_different_formula(self):
        self.prepare()
        changed = self.formula + b"# manual adjustment\n"
        self.current.write_bytes(changed)
        with self.assertRaisesRegex(ValueError, "same version"):
            self.prepare()
        self.assertEqual(self.current.read_bytes(), changed)

    def test_the_tags_generator_verifies_the_asset_main_regenerates_it(self):
        tagged = self.formula + b"# as the tag's generator wrote it\n"
        self.published.write_bytes(tagged)
        self.write_checksums()
        self.metadata.write_text(json.dumps(self.release))
        generator = self.root / "tagged_generator.py"
        generator.write_text(
            "import pathlib, sys\n"
            f"pathlib.Path(sys.argv[-1]).write_bytes({tagged!r})\n"
        )
        request = prepare_update("v0.2.0", self.metadata, self.assets, self.current,
                                 commit=self.commit, kind="agent", generator=generator)
        self.assertEqual(base64.b64decode(request["content"]), self.formula)
        self.assertEqual(self.published.read_bytes(), tagged)
        self.assertIsNone(prepare_update("v0.2.0", self.metadata, self.assets,
                                        self.current, commit=self.commit, kind="agent",
                                        generator=generator))
        self.published.write_bytes(tagged + b"# unexpected\n")
        self.write_checksums()
        with self.assertRaisesRegex(ValueError, "generated agent"):
            prepare_update("v0.2.0", self.metadata, self.assets, self.current,
                           commit=self.commit, kind="agent", generator=generator)

    def test_requires_matching_published_stable_release(self):
        for field, value in [
            ("draft", True), ("prerelease", True), ("published_at", None),
            ("tag_name", "v0.3.0"), ("draft", None),
        ]:
            with self.subTest(field=field):
                original = self.release[field]
                self.release[field] = value
                with self.assertRaises(ValueError):
                    self.prepare()
                self.release[field] = original
        for tag in ["v0.2.0-rc.1", "v01.2.0", "../v0.2.0", "0.2.0"]:
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                self.prepare(tag)
        self.assertFalse(self.current.exists())

    def test_checks_the_assets_and_the_exact_formula(self):
        for path in [self.archive, self.published,
                     self.assets / "source-commit.txt"]:
            with self.subTest(path=path.name):
                original = path.read_bytes()
                path.write_bytes(original + b"changed")
                with self.assertRaisesRegex(ValueError, "checksum"):
                    self.prepare()
                path.write_bytes(original)
        self.published.write_bytes(self.formula + b"# unexpected\n")
        self.write_checksums()
        with self.assertRaisesRegex(ValueError, "generated agent"):
            self.prepare()
        self.assertFalse(self.current.exists())

    def test_assets_must_come_from_the_tags_current_commit(self):
        built = self.commit
        for commit in ["b" * 40, built[:7], "", built.upper()]:
            with self.subTest(commit=commit), self.assertRaisesRegex(ValueError, "built from"):
                self.commit = commit
                self.prepare()
        self.commit = built
        (self.assets / "source-commit.txt").write_text("b" * 40 + "\n")
        self.write_checksums()
        with self.assertRaisesRegex(ValueError, "built from"):
            self.prepare()
        self.assertFalse(self.current.exists())

    def test_rejects_missing_or_duplicate_checksum(self):
        checksums = self.assets / "checksums.txt"
        original = checksums.read_text()
        for content in ["", original + original]:
            with self.subTest(content=content):
                checksums.write_text(content)
                with self.assertRaises(ValueError):
                    self.prepare()


class FormulaUpdateTest(unittest.TestCase):
    def test_each_formula_is_checked_and_versioned_by_the_source_archive(self):
        for name in ["agent", "sonny", "sonny-mac"]:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                assets = root / "assets"
                assets.mkdir()
                archive = assets / "agent-0.2.0.tar.gz"
                archive.write_bytes(b"source")
                formula = render_formula(name, "0.2.0", archive).encode()
                published = assets / f"{name}-formula.rb"
                published.write_bytes(formula)
                (assets / "source-commit.txt").write_text("a" * 40 + "\n")
                (assets / "checksums.txt").write_text("".join(
                    f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
                    for path in [archive, published, assets / "source-commit.txt"]))
                metadata = root / "release.json"
                metadata.write_text(json.dumps({
                    "tag_name": "v0.2.0", "draft": False, "prerelease": False,
                    "published_at": "2026-10-26T00:00:00Z"}))
                current = root / "tap" / "Formula" / f"{name}.rb"
                prepare = lambda: prepare_update("v0.2.0", metadata, assets, current,
                                                 commit="a" * 40, kind=name,
                                                 generator=Path(homebrew_formula.__file__))
                request = prepare()
                self.assertEqual(base64.b64decode(request["content"]), formula)
                self.assertEqual(request["message"], f"Update {name} to 0.2.0")
                # The same release again writes nothing; an older one is
                # replaced, even when it was built another way.
                self.assertIsNone(prepare())
                current.write_text(
                    'url "https://github.com/lydakis/agent/releases/download/v0.1.0/sonny-0.1.0.tar.gz"\n')
                self.assertIn("sha", prepare())
                published.write_bytes(formula + b"# changed\n")
                with self.assertRaises(ValueError):
                    prepare()


if __name__ == "__main__":
    unittest.main()
