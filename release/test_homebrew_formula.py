import hashlib
from pathlib import Path
import tempfile
import unittest

from homebrew_formula import render_formula


class FormulaTest(unittest.TestCase):
    def render(self, name):
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "agent-0.3.0.tar.gz"
            archive.write_bytes(b"source")
            return render_formula(name, "0.3.0", archive)

    def test_both_build_from_the_pinned_source_archive(self):
        for name in ["agent", "sonny"]:
            with self.subTest(name=name):
                formula = self.render(name)
                self.assertTrue(formula.startswith(f"class {name.capitalize()} < Formula\n"))
                self.assertIn(f'  sha256 "{hashlib.sha256(b"source").hexdigest()}"', formula)
                self.assertIn("/releases/download/v0.3.0/agent-0.3.0.tar.gz", formula)
                # The version comes from the archive's name; stating it
                # again is what brew audit calls redundant.
                self.assertNotIn('  version "', formula)
                self.assertIn('  depends_on "rust" => :build\n', formula)
                # Built on the person's machine, on macOS or Linux.
                self.assertNotIn("depends_on :macos", formula)
                self.assertNotIn("releases/download/v0.3.0/sonny", formula)

    def test_optional_app_builds_only_swift_and_embeds_the_matching_helper(self):
        app = self.render("sonny-mac")
        self.assertTrue(app.startswith("class SonnyMac < Formula"))
        self.assertIn(f'  sha256 "{hashlib.sha256(b"source").hexdigest()}"', app)
        self.assertIn("/releases/download/v0.3.0/agent-0.3.0.tar.gz", app)
        self.assertIn('depends_on "lydakis/agent/sonny"', app)
        self.assertIn('depends_on macos: :sequoia', app)
        self.assertIn('depends_on xcode: ["26.0", :build]', app)
        self.assertNotIn('depends_on "rust"', app)
        self.assertNotIn('  head ', app)
        self.assertIn('system "sonny/mac/package.sh", "--release", version.to_s', app)
        self.assertIn('formula_opt_bin("sonny")/"sonny"', app)
        self.assertIn('formula_opt_bin("agent")/"agent"', app)
        self.assertIn('Contents/Resources/AgentPath', app)
        self.assertIn('libexec.install ".local/Sonny.app"', app)
        self.assertIn('exec /usr/bin/open "#{opt_libexec}/Sonny.app"', app)
        self.assertIn('"/usr/bin/codesign", "--verify"', app)
        self.assertIn('Contents/Helpers/sonny --version', app)
        for terminal in ["agent", "sonny"]:
            self.assertNotIn("sonny-mac", self.render(terminal))
            self.assertNotIn("swift", self.render(terminal))

    def test_agent_gives_just_agent(self):
        formula = self.render("agent")
        self.assertIn('    system "cargo", "install", *std_cargo_args\n', formula)
        self.assertIn('shell_output("#{bin}/agent --version")', formula)
        self.assertNotIn("lydakis/agent/agent", formula)

    def test_agent_carries_the_way_back_to_an_older_store(self):
        formula = self.render("agent")
        # Beside the daemon in every release, and run by brew test.
        self.assertIn(
            '    system "cargo", "install", *std_cargo_args\n'
            '    libexec.install "release/store_down.py", "release/store_lift_yields.py"\n',
            formula,
        )
        self.assertIn('shell_output("#{libexec}/store_down.py --help")', formula)
        self.assertNotIn("store_down.py", self.render("sonny"))

    def test_agent_on_linux_builds_in_its_bubblewrap(self):
        formula = self.render("agent")
        # The daemon never looks bwrap up on PATH, so the build fixes where
        # Homebrew's is; macOS sandboxes with Seatbelt and needs neither.
        self.assertIn('  on_linux do\n    depends_on "bubblewrap"\n  end\n', formula)
        self.assertIn(
            '    ENV["AGENT_BWRAP"] = (formula_opt_bin("bubblewrap")/"bwrap").to_s if OS.linux?\n'
            '    system "cargo", "install", *std_cargo_args\n',
            formula,
        )

    def test_sonny_pulls_in_agent(self):
        formula = self.render("sonny")
        self.assertIn('  depends_on "lydakis/agent/agent"\n  depends_on "ripgrep"\n', formula)
        self.assertNotIn('agent-browser', formula)
        self.assertIn('*std_cargo_args(path: "sonny")', formula)
        self.assertIn('shell_output("#{bin}/sonny --version")', formula)
        # Its voice helper goes beside it, reaching the mic through ALSA on
        # Linux.
        self.assertIn('*std_cargo_args(path: "voice")', formula)
        self.assertIn('shell_output("#{bin}/sonny-voice --version")', formula)
        self.assertIn('  on_linux do\n    depends_on "pkgconf" => :build\n    depends_on "alsa-lib"\n  end\n',
                      formula)
        # Sonny finds the daemon by the agent formula's opt path itself, so
        # launchd's trigger fires need no wrapper.
        self.assertNotIn("write_env_script", formula)

    def test_rejects_invalid_versions_and_wrong_archive(self):
        for version in ["v0.1.0", "0.1", '0.1.0"', "01.2.3"]:
            with self.subTest(version=version), self.assertRaises(ValueError):
                render_formula("agent", version, Path("missing.tar.gz"))
        with self.assertRaises(ValueError):
            render_formula("agent", "0.1.0", Path("agent-0.2.0.tar.gz"))
        with self.assertRaises(ValueError):
            render_formula("sonny", "0.1.0", Path("sonny-0.1.0.tar.gz"))


if __name__ == "__main__":
    unittest.main()
