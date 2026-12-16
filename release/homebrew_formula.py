"""Generate source-built Homebrew formulas for Agent, terminal Sonny and
the optional native macOS workspace from one release archive."""

import argparse
import hashlib
from pathlib import Path
import re


VERSION = r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?"


def archive_name(version: str) -> str:
    return f"agent-{version}.tar.gz"


# Each formula's description, what it needs, how it is built,
# and its test.
FORMULAS = {
    "agent": (
        "Small daemon that hosts many durable AI agents",
        # On Linux a sandboxed bot's commands run in bubblewrap (the daemon
        # confines nothing unless a client asks; Sonny's agents are
        # sandboxed by default), which it never looks up on PATH: the
        # build fixes where this one is.
        '  depends_on "rust" => :build\n  on_linux do\n    depends_on "bubblewrap"\n  end\n',
        # The way back to an older release's store (release/store_down.py)
        # goes with each release, since only the release being left knows
        # its own steps.
        '    ENV["AGENT_BWRAP"] = (formula_opt_bin("bubblewrap")/"bwrap").to_s if OS.linux?\n'
        '    system "cargo", "install", *std_cargo_args\n'
        '    libexec.install "release/store_down.py", "release/store_lift_yields.py"\n',
        '    assert_equal "agent-runtime #{version}", shell_output("#{bin}/agent --version").strip\n'
        '    assert_match "store_down.py STORE SCHEMA", shell_output("#{libexec}/store_down.py --help")\n',
    ),
    "sonny": (
        "Terminal coordinator for a daemon that hosts many durable AI agents",
        # Sonny starts this daemon when none runs, by its `opt` path, which
        # outlasts the versions upgrades remove. Its bots search code with
        # `rg`, as other harnesses' agents do. Sonny installs its own
        # agent-browser, at the version its tools list. Its voice helper
        # (/voice) goes beside it; on Linux it reaches the mic through ALSA.
        '  depends_on "rust" => :build\n  depends_on "lydakis/agent/agent"\n  depends_on "ripgrep"\n\n'
        '  on_linux do\n    depends_on "pkgconf" => :build\n    depends_on "alsa-lib"\n  end\n',
        '    system "cargo", "install", *std_cargo_args(path: "sonny")\n'
        '    system "cargo", "install", *std_cargo_args(path: "voice")\n',
        '    assert_equal "sonny #{version}", shell_output("#{bin}/sonny --version").strip\n'
        '    assert_equal "sonny-voice #{version}", shell_output("#{bin}/sonny-voice --version").strip\n',
    ),
    # The terminal formula builds the matching Rust helper once. Keep a
    # signed copy inside the app so a subsequent CLI upgrade cannot swap it.
    # Swift comes from the Command Line Tools Homebrew already needs, so
    # no full Xcode: package.sh builds against their macOS 26 SDK when
    # Xcode's SwiftUI plugin isn't there.
    "sonny-mac": (
        "Native macOS workspace for Sonny leads and tasks",
        '  depends_on "lydakis/agent/agent"\n  depends_on "lydakis/agent/sonny"\n  depends_on macos: :sequoia\n',
        '''    system "sonny/mac/package.sh", "--release", version.to_s, formula_opt_bin("sonny")/"sonny",
           formula_opt_bin("agent")/"agent", *std_swift_args
    libexec.install ".local/Sonny.app"
    (bin/"sonny-mac").write <<~SH
      #!/bin/bash
      exec /usr/bin/open "#{opt_libexec}/Sonny.app"
    SH
    (bin/"sonny-mac").chmod 0755
''',
        '''    app = libexec/"Sonny.app"
    assert_path_exists app/"Contents/MacOS/Sonny"
    assert_path_exists Pathname((app/"Contents/Resources/AgentPath").read)
    assert_equal "sonny #{version}", shell_output("#{app}/Contents/Helpers/sonny --version").strip
    system "/usr/bin/codesign", "--verify", "--deep", "--strict", app
''',
    ),
}


def render_formula(name: str, version: str, archive: Path) -> str:
    if not re.fullmatch(VERSION, version):
        raise ValueError("expected a release version such as 0.1.0 or 0.1.0-rc.1")
    if archive.name != archive_name(version):
        raise ValueError("source archive name must match the release version")
    desc, depends, install, test = FORMULAS[name]
    sha256 = hashlib.sha256(archive.read_bytes()).hexdigest()
    # Homebrew reads the version from the archive's name.
    # Only a stamped release can match the app's installed helper.
    head = '' if name == "sonny-mac" else '  head "https://github.com/lydakis/agent.git", branch: "main"\n'
    class_name = "".join(part.capitalize() for part in name.split("-"))
    return f'''class {class_name} < Formula
  desc "{desc}"
  homepage "https://github.com/lydakis/agent"
  url "https://github.com/lydakis/agent/releases/download/v{version}/{archive_name(version)}"
  sha256 "{sha256}"
  license any_of: ["MIT", "Apache-2.0"]
{head}
  livecheck do
    url :stable
    strategy :github_latest
  end

{depends}
  def install
{install}  end

  test do
{test}  end
end
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("name", choices=sorted(FORMULAS))
    parser.add_argument("version")
    parser.add_argument("archive", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        formula = render_formula(args.name, args.version, args.archive)
    except (ValueError, OSError) as error:
        parser.error(str(error))
    args.output.write_text(formula)


if __name__ == "__main__":
    main()
