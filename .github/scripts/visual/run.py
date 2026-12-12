"""One runner, no real services. Each executable runs in a fresh synthetic home."""

import json
from pathlib import Path
import shutil
import subprocess
import sys

import render

HERE = Path(__file__).resolve().parent
REPO = "https://github.com/lydakis/agent.git"
PINS = {
    "fit-base": "63336d668687d53369f7270ddf7b146c9b959506",
    "fit": "8c017c4312a2f2ce3c706e2468c98a18c6c01142",
    "redraw-base": "b96e38098b7e7a7ea16c5e43ff5f8149e154637c",
    "redraw": "7d1a8125195cded9962cf626dc9b069be470cbaf",
    "maintenance": "3e84ddc3c08671e505fe671a04ca674d44bce581",
}


def overlay(src, module):
    # Include the adapters only in each existing #[cfg(test)] module.
    path = src / f"{module}.rs"
    text = path.read_text()
    anchor = "mod tests {\n"
    if text.count(anchor) != 1:
        raise ValueError(f"ambiguous test module in {module}")
    path.write_text(text.replace(anchor, anchor + f'    include!("visual_{module}.rs");\n'))
    shutil.copyfile(HERE / path.name, src / f"visual_{module}.rs")


def capture(scratch, name, revision):
    tree = scratch / ("src-" + name)
    subprocess.run(["git", "fetch", "--no-tags", "--depth=1", REPO, revision], check=True)
    subprocess.run(["git", "worktree", "add", "--detach", tree, revision], check=True)
    src = tree / "sonny/src"
    shutil.copyfile(HERE / "capture.rs", src / "capture.rs")
    with (src / "main.rs").open("a") as main:
        main.write("\n#[cfg(test)]\nmod capture;\n")
    if name.startswith("fit"):
        overlay(src, "screen")
        tests = ["screen::tests::visual_exact_fit"]
    elif name.startswith("redraw"):
        overlay(src, "drawing")
        tests = ["drawing::tests::visual_descriptions"]
        if name == "redraw":
            tests += [
                "drawing::tests::sidecar_io_leaves_the_lock_free_and_publishes_late_rows_together",
                "drawing::tests::a_drawn_picture_leaves_nothing_in_memory_and_its_rows_still_take_it",
            ]
    else:
        overlay(src, "background")
        overlay(src, "main")
        tests = ["tests::visual_maintenance"]

    print(name, revision, flush=True)
    build = subprocess.check_output([
        "cargo", "test", "--locked", "-p", "sonny", "--bin", "sonny",
        "--no-run", "--message-format=json-render-diagnostics",
    ], cwd=tree)
    (exe,) = [msg["executable"] for msg in map(json.loads, build.splitlines())
              if msg.get("executable") and msg["target"]["name"] == "sonny"]
    home = scratch / name
    home.mkdir()
    tmp = home / "tmp"
    tmp.mkdir()
    env = dict(HOME=str(home), TMPDIR=str(tmp), LANG="C.UTF-8", TZ="UTC",
               PATH="/usr/bin:/bin", REVISION=revision)
    for test in tests:
        print("running:", test, flush=True)
        log = subprocess.check_output([exe, "--exact", test], cwd=home, env=env,
                                      text=True, timeout=90)
        if "1 passed; 0 failed" not in log:
            raise RuntimeError(f"test did not run: {test}")
        print("passed:", test, flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("capture assertions must be enabled")
    scratch = Path(sys.argv[1]).resolve()
    for name, revision in PINS.items():
        capture(scratch, name, revision)
    harness = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    render.render(scratch, PINS, harness)
