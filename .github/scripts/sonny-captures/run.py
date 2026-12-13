"""One hosted screenshot pass. Only synthetic TestBackend cells become PNGs."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import traceback

HERE = Path(__file__).resolve().parent
VISUAL = Path("adapter/.github/scripts/visual").resolve()
PINS = {
    "adapter": ("33be18f514da2857d372f4fd3148b44c2d5ef739",
                 "25baf86995c7a45a12b5c4ec990ca710c23fe1c9"),
    "machine": ("828585a4774f5bc64c85cb8814313429d0d8e632",
                 "ff336e192239dff4dd426b6cb811fde458a510fb"),
    "switch": ("b3b5bfa27f9d8c95ddee4fadd1f5af6dbb3c9476",
                "96fa06c089b4e08eca58fae2ed0a23425a056078"),
    "voice": ("2fa96c5cba0222b96f68af75401e185833d59069",
               "ddf116c2bef6b2c3717d77a8b3fee2a3e09efa4d"),
}
# One exact test per detached tree. Each entry is width, height, required and absent text.
TESTS = {
    "voice": ("tests::capture_voice_context", {
        "voice": (80, 14, ["Which tests passed?", "All 40 tests passed.", "voice catching up"], []),
        "voice-short": (80, 14, ["Which tests passed?", "All 40 tests passed.",
                                 "voice context is incomplete"], []),
    }),
    "switch": ("key_loop_test::capture_1878_switch", {
        "switch": (34, 16, ["beta.lead", "not sent", "Review the notes.", "Keep both versions."],
                   ["Check the totals."]),
        "switch-back": (34, 16, ["alpha.lead", "Check the totals."],
                        ["beta.lead", "Review the notes.", "Check the date.", "Keep both versions."]),
    }),
    "machine": ("tests::capture_1882", {
        "machine-folded": (60, 10, ["Machine"], ["workspace disk low"]),
        "machine": (60, 10, ["Machine", "workspace disk low", "9 GiB free"], []),
    }),
}


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True).strip()


def verify(repo, commit, tree=None):
    if git(repo, "rev-parse", "HEAD") != commit or git(repo, "status", "--porcelain"):
        raise ValueError(f"wrong or dirty checkout: {repo}")
    actual = git(repo, "rev-parse", "HEAD^{tree}")
    if tree and actual != tree:
        raise ValueError(f"wrong tree: {repo}")
    print(repo, commit, actual)


def contrast(render, cell):
    # Same color mapping as the pinned renderer. Reverse swaps the colors,
    # which does not change their contrast ratio.
    from PIL import ImageColor

    def luminance(rgb):
        def linear(channel):
            c = channel / 255
            return c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4

        r, g, b = ImageColor.getrgb(rgb) if isinstance(rgb, str) else rgb
        return 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)

    ink = render.color(cell[1], "#9aa6b0" if cell[4] else render.FG)
    paper = render.color(cell[2], render.BG)
    lo, hi = sorted((luminance(ink), luminance(paper)))
    return (hi + 0.05) / (lo + 0.05)


def capture(name, scratch, render):
    revision, tree = PINS[name]
    test, frames = TESTS[name]
    work = scratch / ("src-" + name)
    git(name, "worktree", "add", "--detach", str(work), revision)
    verify(work, revision, tree)
    src = work / "sonny/src"
    main = src / "main.rs"
    overlay = HERE / f"{name}.rs"
    print(name, test, "fixture", render.digest(overlay), "lock", render.digest(work / "Cargo.lock"))
    shutil.copyfile(VISUAL / "capture.rs", src / "capture.rs")
    shutil.copyfile(HERE / "palette.rs", src / "palette.rs")
    shutil.copyfile(overlay, src / "visual_fixture.rs")
    with main.open("a") as out:
        out.write("\n#[cfg(test)]\nmod capture;\n#[cfg(test)]\nmod palette;\n")
    include = 'include!("visual_fixture.rs");\n'
    if name == "switch":
        # The entire key_loop_test module is test-only.
        with (src / "key_loop_test.rs").open("a") as out:
            out.write("\n" + include)
    else:
        anchor = "#[cfg(test)]\nmod tests {\n"
        source = main.read_text()
        if source.count(anchor) != 1:
            raise ValueError("ambiguous test module")
        main.write_text(source.replace(anchor, anchor + "    " + include))

    build = subprocess.check_output([
        "cargo", "test", "--locked", "-p", "sonny", "--bin", "sonny",
        "--no-run", "--message-format=json-render-diagnostics",
    ], cwd=work)
    (exe,) = [msg["executable"] for msg in map(json.loads, build.splitlines())
              if msg.get("executable") and msg["target"]["name"] == "sonny"]
    home = scratch / name
    tmp = home / "tmp"
    tmp.mkdir(parents=True)
    env = dict(HOME=str(home), TMPDIR=str(tmp), LANG="C.UTF-8", TZ="UTC",
               PATH="/usr/bin:/bin", REVISION=revision)
    log = subprocess.check_output([exe, "--exact", test], cwd=home, env=env,
                                  text=True, timeout=90)
    if "1 passed; 0 failed" not in log or f"test {test} ... ok" not in log:
        raise RuntimeError(f"test did not run: {test}")
    print("passed", test)
    for stem, (width, height, wanted, absent) in frames.items():
        path = home / f"{stem}.json"
        rows = json.loads(path.read_text())
        assert len(rows) == height and all(len(row) == width for row in rows), stem
        text = "\n".join("".join(cell[0] for cell in row) for row in rows)
        assert all(s in text for s in wanted) and not any(s in text for s in absent), stem
        # Check the visible witnesses, not just the existence of their strings.
        for words in wanted:
            ratios = []
            for row in rows:
                cells = [cell for cell in row for _ in cell[0]]
                start = "".join(cell[0] for cell in row).find(words)
                if start >= 0:
                    ratios.extend(contrast(render, c) for c in cells[start:start + len(words)]
                                  if c[0].strip())
            floor = 4.5 if name == "switch" else 3.0
            assert ratios and min(ratios) >= floor, (stem, words, ratios)
            print(stem, "witness contrast", round(min(ratios), 2))
        # Use only the terminal rectangle: no labels, added marks or redraws.
        panel = render.panel("", rows, width, height)
        shot = panel.crop((16, 48, 16 + width * render.W, 48 + height * render.H))
        png = home / f"{stem}.png"
        shot.save(png)
        with render.Image.open(png) as check:
            check.load()
            assert check.size == shot.size and check.tobytes() == shot.tobytes()
        print(stem, width, height, "cells", render.digest(path), "png", render.digest(png))
    for stem in frames:
        shutil.copyfile(home / f"{stem}.png", Path("evidence") / f"{stem}.png")


def main():
    if not __debug__ or os.environ["GITHUB_RUN_ATTEMPT"] != "1":
        raise ValueError("one attempt with assertions required")
    print("run", os.environ["GITHUB_RUN_ID"])
    verify("repo", os.environ["EVIDENCE_COMMIT"])
    for name, pin in PINS.items():
        verify(name, *pin)
    sys.path.insert(0, str(VISUAL))
    import render

    assert (render.BG, render.FG) == ("#14191f", "#e5e9ed")
    for path in [Path(__file__), HERE / "palette.rs", VISUAL / "capture.rs", VISUAL / "render.py", *render.FONTS]:
        print(path.name, render.digest(path))
    Path("evidence").mkdir()
    scratch = Path(tempfile.mkdtemp())
    failed = []
    for name in TESTS:
        try:
            capture(name, scratch, render)
        except Exception:
            # Keep independent verified arms but fail the job. Never retry.
            traceback.print_exc()
            failed.append(name)
    if failed:
        raise RuntimeError(f"missing captures: {failed}")


if __name__ == "__main__":
    main()
