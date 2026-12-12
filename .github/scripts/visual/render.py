"""Rasterize captured cells only. Labels outside the frames explain each transition."""

from hashlib import sha256
import json
from pathlib import Path
import re

from PIL import Image, ImageDraw, ImageFont, __version__

BG, FG, ACCENT = "#14191f", "#e5e9ed", "#8ecbc5"
COLORS = dict(Black="#090d11", Red="#ec7971", Green="#88c496", Yellow="#eac675",
              Blue="#75abf0", Magenta="#c48fd3", Cyan=ACCENT, Gray="#c5ccd3",
              DarkGray="#8c979f", White="#ffffff")
FONTS = [Path("/usr/share/fonts/truetype/dejavu") / f"DejaVuSansMono{suffix}.ttf"
         for suffix in ("", "-Bold", "-Oblique", "-BoldOblique")]
FACE = [ImageFont.truetype(str(f), 18) for f in FONTS]
W, H = 11, 25


def color(name, fallback):
    if name.startswith("Rgb("):
        return tuple(map(int, re.findall(r"\d+", name)))
    if name.startswith("Indexed("):
        n = int(name[8:-1])
        if n >= 232:
            return (8 + 10 * (n - 232),) * 3
        if n >= 16:
            return tuple([0, 95, 135, 175, 215, 255][(n - 16) // p % 6] for p in (36, 6, 1))
        name = list(COLORS)[n % 8]
    return COLORS.get(name.removeprefix("Light"), fallback)


def panel(label, rows, width, height):
    assert len(rows) <= height and all(len(row) == width for row in rows)
    image = Image.new("RGB", (W * width + 32, H * height + 62), "#202932")
    draw = ImageDraw.Draw(image)
    draw.text((16, 20), label, font=FACE[1], fill=ACCENT, anchor="lm")
    draw.rectangle((0, 36, image.width, H * len(rows) + 61), fill=BG)
    for y, row in enumerate(rows):
        for x, (ch, fg, bg, bold, dim, under, rev, italic) in enumerate(row):
            ink, paper = color(fg, "#9aa6b0" if dim else FG), color(bg, BG)
            if rev:
                ink, paper = paper, ink
            left, top = 16 + W * x, 48 + H * y
            draw.rectangle((left, top, left + W - 1, top + H - 1), fill=paper)
            draw.text((left, top + 19), ch, font=FACE[bold + 2 * italic], anchor="ls", fill=ink)
            if under:
                draw.line((left, top + 21, left + W - 1, top + 21), fill=ink)
    return image


def pair(left, right):
    assert left.size == right.size
    image = Image.new("RGB", (left.width * 2 + 4, left.height), "#38444f")
    image.paste(left)
    image.paste(right, (left.width + 4, 0))
    return image


def output(name, frames, still):
    assert all(frame.size == frames[0].size for frame in frames)
    for ext in ("png", "gif"):
        path = Path("evidence") / f"{name}.{ext}"
        if ext == "png":
            frames[still].save(path)
        else:
            frames[0].save(path, save_all=True, append_images=frames[1:], duration=1800, loop=0)
        with Image.open(path) as check:
            assert check.size == frames[0].size
            assert check.n_frames == (1 if ext == "png" else len(frames))
            for i in range(check.n_frames):
                check.seek(i)
                check.load()


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def render(scratch, pins, harness):
    out = Path("evidence")
    out.mkdir()
    raw = {}

    def load(tree, name):
        path = scratch / tree / f"{name}.json"
        assert not path.is_symlink()
        raw[f"{tree}/{name}"] = digest(path)
        rows = json.loads(path.read_text())
        text = ["".join(cell[0] for cell in row).strip() for row in rows]
        return rows, text

    def fit(tree, event, label):
        rows, text = load(tree, event)
        start = 0 if event == "reading" or (tree == "fit" and event in ("growth", "shrink")) else 3
        count = 5 if event in ("shrink", "latest") else 8
        assert text == [f"row {i}" for i in range(start, start + count)], (tree, event)
        side = "Base" if tree.endswith("-base") else "Head"
        return panel(f"{side} / {label}", rows, 20, 8)

    fit_frames = [pair(fit("fit-base", k, title), fit("fit", k, title)) for k, title in (
        ("reading", "Page Up"), ("growth", "Reply grows"), ("down", "Page Down"),
        ("reading", "Page Up"), ("shrink", "8 to 5 rows"), ("latest", "Latest"),
    )]
    output("exact-fit", fit_frames, 1)

    def redraw(tree, event):
        rows, text = load(tree, event)
        base = tree.endswith("-base")
        if event == "waiting":
            assert text == ["drawing the picture…"] * 2
        else:
            names = ("back", "back") if base else ("front", "back")
            assert text == [f"▣ {s} (missing.png)" for s in names]
        label = "Base" if base else "Head"
        return panel(f"{label} / {event}", rows, 32, 2)

    output("redraw", [pair(redraw("redraw-base", k), redraw("redraw", k))
                      for k in ("waiting", "landed")], 1)

    def crop(event, label, phrases):
        rows, text = load("maintenance", event)
        if event == "picker":
            names = " ".join(text)
            assert ".reviewer" not in names and ".memory-cleanup-7" not in names
            assert names.count(".memory-cleanup-2") == 1
        selected = [i for i, line in enumerate(text) if any(p in line for p in phrases)]
        assert all(any(p in line for line in text) for p in phrases)
        if event == "failure":
            assert len(rows) == 8 and "login expired" in text[3]
        else:
            assert len(selected) == len(phrases)
            rows = [rows[i] for i in selected]
        return panel(label, rows, 70, 8)

    output("maintenance", [
        crop("picker", "/switch", ["shop.lead", "shop.fix", "shop.memory-cleanup-2"]),
        crop("failure", "/background / cleanup", [".memory-cleanup-4", "provider_failed"]),
        crop("linked", "Link target / .memory-cleanup-4", ["Reviewing changed memory entries."]),
        crop("closed", "/switch .memory-cleanup-7 / closed", ["Checked the changes. No duplicate entries."]),
    ], 1)

    expected = {f"{stem}.{ext}" for stem in ("exact-fit", "redraw", "maintenance")
                for ext in ("png", "gif")}
    assert {p.name for p in out.iterdir()} == expected
    manifest = dict(harness=harness, revisions=pins, pillow=__version__,
                    fonts={f.name: digest(f) for f in FONTS}, cells=raw,
                    outputs={f: digest(out / f) for f in sorted(expected)})
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
