"""Only reviewed Git checkouts. No fetches in the fixtures or edits in product checkouts."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

PINS = {
    "adapter": ("33be18f514da2857d372f4fd3148b44c2d5ef739",
                 "25baf86995c7a45a12b5c4ec990ca710c23fe1c9"),
    "fit": ("8c017c4312a2f2ce3c706e2468c98a18c6c01142",
             "9834852f1d6ab671257ae391f7a8a976bccd07ba"),
    "fit-base": ("63336d668687d53369f7270ddf7b146c9b959506",
                  "4d2e09b5d3f0f45b5c0a9fc2161e7944cb9e180a"),
    "harness": ("c93875d815755477b9beff36a933bc1b2fb826d8",
                 "b6452cfde6270043de854baab6a88d0f84aa6a74"),
    "maintenance": ("e113ad6b828c38381efb37754fdd36011b9130ee",
                     "c547da39de1423f7dd56249d76b473adef4f90bb"),
    "product": ("b9cbb09d035db8b7c8ebe0e8ef6c21456c3c0523",
                 "d0638e84555a0417d8970643b67dddd439e15cb9"),
    "redraw": ("7d1a8125195cded9962cf626dc9b069be470cbaf",
                "f6f983b548bb75c951df29ce7edc5da7ba4039c6"),
    "redraw-base": ("b96e38098b7e7a7ea16c5e43ff5f8149e154637c",
                     "eded91c5a8c89a002b95d1152e6cd129aaa7f6ef"),
}

VISUAL = Path("adapter/.github/scripts/visual").resolve()
CAPTURES = {
    "fit-base": ("screen",),
    "fit": ("screen",),
    "redraw-base": ("drawing",),
    "redraw": ("drawing",),
    "maintenance": ("background", "main"),
}


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True).strip()


def verify(path, commit, tree=None):
    if git(path, "rev-parse", "HEAD") != commit or git(path, "status", "--porcelain"):
        raise ValueError(f"wrong or dirty checkout: {path}")
    actual = git(path, "rev-parse", "HEAD^{tree}")
    if tree and actual != tree:
        raise ValueError(f"wrong tree: {path}")
    print(path, commit, actual, flush=True)


def capture(scratch, name, revision, modules):
    # Each overlay is a fresh detached worktree, so the build script and
    # capture::save can check which revision produced the cells.
    tree = scratch / ("src-" + name)
    git(name, "worktree", "add", "--detach", str(tree), revision)
    verify(tree, *PINS[name])
    src = tree / "sonny/src"
    shutil.copyfile(VISUAL / "capture.rs", src / "capture.rs")
    with (src / "main.rs").open("a") as main:
        main.write("\n#[cfg(test)]\nmod capture;\n")
    for module in modules:
        path = src / f"{module}.rs"
        text = path.read_text()
        anchor = "mod tests {\n"
        if text.count(anchor) != 1:
            raise ValueError(f"ambiguous test module: {module}")
        path.write_text(text.replace(anchor, anchor + f'    include!("visual_{module}.rs");\n'))
        shutil.copyfile(VISUAL / path.name, src / f"visual_{module}.rs")

    if name.startswith("fit"):
        tests = ["screen::tests::visual_exact_fit"]
    elif name.startswith("redraw"):
        tests = ["drawing::tests::visual_descriptions"]
        if name == "redraw":
            tests += [
                "drawing::tests::sidecar_io_leaves_the_lock_free_and_publishes_late_rows_together",
                "drawing::tests::a_drawn_picture_leaves_nothing_in_memory_and_its_rows_still_take_it",
            ]
    else:
        tests = ["tests::visual_maintenance"]

    build = subprocess.check_output([
        "cargo", "test", "--locked", "-p", "sonny", "--bin", "sonny",
        "--no-run", "--message-format=json-render-diagnostics",
    ], cwd=tree)
    (exe,) = [msg["executable"] for msg in map(json.loads, build.splitlines())
              if msg.get("executable") and msg["target"]["name"] == "sonny"]
    for i, test in enumerate(tests):
        # Only the first test in each arm writes cells for the renderer.
        home = scratch / (name if i == 0 else f"{name}-{i}")
        home.mkdir()
        tmp = home / "tmp"
        tmp.mkdir()
        env = dict(HOME=str(home), TMPDIR=str(tmp), LANG="C.UTF-8", TZ="UTC",
                   PATH="/usr/bin:/bin", REVISION=revision)
        print("running:", name, test, flush=True)
        log = subprocess.check_output([exe, "--exact", test], cwd=home, env=env,
                                      text=True, timeout=90)
        if "1 passed; 0 failed" not in log or f"test {test} ... ok" not in log:
            raise RuntimeError(f"test did not run: {test}")
        print("passed:", name, test, flush=True)
    return tests


def captures(head):
    sys.path.insert(0, str(VISUAL))
    import render

    scratch = Path(tempfile.mkdtemp())
    files = ("capture.rs", "screen.rs", "drawing.rs", "background.rs", "main.rs", "render.py")
    adapters = {name: render.digest(VISUAL / name) for name in files}
    locks = {name: render.digest(Path(name) / "Cargo.lock") for name in CAPTURES}
    revisions = {name: PINS[name][0] for name in CAPTURES}
    tests = {name: capture(scratch, name, revisions[name], modules)
             for name, modules in CAPTURES.items()}
    render.render(scratch, revisions, head)
    path = Path("evidence/manifest.json")
    manifest = json.loads(path.read_text())
    manifest.update(adapter=PINS["adapter"][0], tests=tests,
                    adapter_sources=adapters, cargo_locks=locks,
                    driver=render.digest(Path(__file__)),
                    workflow=render.digest(Path("repo/.github/workflows/sonny-evidence.yml")),
                    job=os.environ["GITHUB_JOB"],
                    run=os.environ["GITHUB_RUN_ID"], attempt=os.environ["GITHUB_RUN_ATTEMPT"],
                    trees={name: PINS[name][1] for name in ("adapter", *CAPTURES)})
    path.write_text(json.dumps(manifest, indent=2) + "\n")


def held():
    venv = Path(os.environ["CARGO_TARGET_DIR"]).parent / "venv"
    python = venv / "bin/python"
    subprocess.run([sys.executable, "-m", "venv", "--system-site-packages", venv], check=True)
    subprocess.run([python, "-m", "pip", "install", "--no-cache-dir",
                    "-r", "harness/bench/requirements.txt"], check=True)
    deadline = time.monotonic() + 30 * 60
    for target in (["--bin", "agent"], ["-p", "sonny", "--bin", "sonny"]):
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("release build budget exhausted")
        subprocess.run(["cargo", "build", "--locked", "--release", *target],
                       cwd="product", check=True, timeout=left)
    verify("product", *PINS["product"])
    subprocess.run([python, "-B", "-u", Path(__file__).with_name("held_switch.py"),
                    "--source", "product", "--harness", "harness", "--adapter", "adapter",
                    "--out", "evidence"], check=True, timeout=25 * 60)


def main():
    (job,) = sys.argv[1:]
    if (not __debug__ or os.environ["GITHUB_RUN_ATTEMPT"] != "1"
            or job not in ("captures", "held") or job != os.environ["GITHUB_JOB"]):
        raise ValueError("unexpected evidence job")
    head = os.environ["EVIDENCE_COMMIT"]
    verify("repo", head)
    arms = CAPTURES if job == "captures" else ("product", "harness")
    for name in ("adapter", *arms):
        verify(name, *PINS[name])

    if job == "captures":
        captures(head)
        stems = ("exact-fit", "redraw", "maintenance")
        expected = {"manifest.json"}
    else:
        held()
        stems = ("draft", "second", "failure")
        expected = {"manifest.json", "ordered.jsonl"}
    expected.update(f"{stem}.{ext}" for stem in stems for ext in ("png", "gif"))
    out = Path("evidence")
    if (out.is_symlink() or {p.name for p in out.iterdir()} != expected
            or any(p.is_symlink() or not p.is_file() or not p.stat().st_size for p in out.iterdir())):
        raise ValueError("incomplete or unexpected evidence")


if __name__ == "__main__":
    main()
