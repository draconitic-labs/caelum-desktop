#!/usr/bin/env python3
"""Makes the page's folder: make.py OUT

Icons, fonts, the desktop's configuration and the launcher's entries go into
one file (system.bin) that the page unpacks into the programs' shared files.
The programs themselves (caelum_web.wasm and the wisp ones) are built with
cargo for wasm32-wasip1 and put in OUT.

  WISP    a checkout of github.com/draconitic-labs/wisp    (../wisp)
  GNOMON  a checkout of github.com/draconitic-labs/gnomon  (../gnomon), with
          gnomon.wasm built; without it the terminal has no gnomon
  SITE    the folder of the site the page is part of; programs and scenes
          whose pages are not in it are left out
  FONTS   a folder with NotoSans-Regular.ttf, NotoSans-Bold.ttf, Hack-Regular.ttf
"""
import hashlib, json, os, re, shutil, sys
from pathlib import Path

HERE = Path(__file__).parent
OUT = Path(sys.argv[1])
BREEZE = Path("/usr/share/icons/breeze-dark")
place = lambda name, near: Path(os.environ.get(name) or HERE.parents[1] / near)
SITE, WISP, GNOMON, FONTS = place("SITE", "site"), place("WISP", "wisp"), place("GNOMON", "gnomon"), place("FONTS", "fonts")
GNOMON_WASM = Path(os.environ.get("GNOMON_WASM") or GNOMON / "target/wasm32-wasip1/release/gnomon.wasm")
HOME = "/home/guest"

# The theme's icons that the panel, the launcher, the menus and the desktop show.
NAMES = """applications-all applications-development applications-education applications-games applications-graphics
applications-internet applications-multimedia applications-office applications-other applications-science applications-system applications-utilities
application-x-executable application-x-zerosize audio-x-generic video-x-generic image-x-generic image-png image-jpeg image-svg+xml image-vnd.dxf
text-x-generic text-plain text-markdown text-html unknown inode-directory folder folder-documents folder-pictures document-new document-open document-open-recent document-properties
document-save edit-clear edit-clear-locationbar-rtl edit-clear-all edit-copy edit-delete edit-none-border edit-rename edit-find folder-new go-next go-previous go-up go-down
list-add list-remove non-starred-symbolic starred-symbolic overflow-menu preferences-desktop-wallpaper preferences-system preferences-system-windows
preferences-system-windows-actions configure configure-shortcuts system-lock-screen system-log-out system-reboot system-search system-shutdown system-suspend system-suspend-hibernate system-run
transform-move transform-scale user-desktop user-desktop-symbolic user-home user-identity user-trash user-trash-full trash-empty utilities-system-monitor utilities-terminal
view-fullscreen view-history view-private view-refresh view-split-left-right view-split-top-bottom view-more-symbolic virtual-desktops window-close window-keep-above window-keep-below
window-maximize window-minimize window-pin window-unpin window-duplicate arrow-down arrow-up arrow-right pin internet-web-browser accessories-calculator preferences-system-time clock
bookmarks favorite favorites compass computer drive-harddisk application-exit document-open-folder emblem-favorite notifications audio-volume-high audio-volume-muted emblem-symbolic-link error dialog-error dialog-ok dialog-cancel dialog-close""".split()

def bundle(out, items):
    index, data = [], []
    for dest, src in items:
        if isinstance(src, tuple):
            index.append([dest, src[0]])
        else:
            b = src.encode() if isinstance(src, str) else src
            index.append([dest, len(b)])
            data.append(b)
    out.write_bytes(json.dumps(index, separators=(",", ":")).encode() + b"\n" + b"".join(data))
    print(out.name, out.stat().st_size, "bytes,", len(index), "files")

def breeze():
    seen = {}
    for name in NAMES:
        for p in BREEZE.glob(f"*/*/{name}.svg"):
            rel = p.relative_to(BREEZE)
            if "@" in str(rel):
                continue
            real = p.resolve()
            seen[str(rel)] = real.read_bytes()
    kept = {str(Path(r).parent) for r in seen}
    text = (BREEZE / "index.theme").read_text()
    sections, head = [], None
    for part in text.split("\n["):
        part = part if part.startswith("[") else "[" + part
        name = part[1:part.index("]")]
        if name == "Icon Theme":
            head = part
        elif name in kept:
            sections.append(part)
    lines = []
    for line in head.splitlines():
        key = line.split("=")[0]
        if key == "Directories":
            line = "Directories=" + ",".join(sorted(kept))
        elif key == "ScaledDirectories":
            continue
        if "[" in key and key != "[Icon Theme]":
            continue
        lines.append(line)
    theme = "\n".join(lines) + "\n\n" + "\n\n".join(s.strip() for s in sections) + "\n"
    out = [("/usr/share/icons/breeze-dark/index.theme", theme)]
    out += [(f"/usr/share/icons/breeze-dark/{r}", b) for r, b in sorted(seen.items())]
    return out

def main():
    OUT.mkdir(parents=True, exist_ok=True)
    # A program whose page is not on the site yet stays out.
    there = lambda a: "frame" not in a or any((SITE / (a["frame"].strip("/") + end)).is_file() for end in ("", ".html", "/index.html"))
    apps = [a for a in json.loads((HERE / "apps.json").read_text()) if there(a)]
    icons = HERE / "icons"
    items = []
    for f in ["NotoSans-Regular", "NotoSans-Bold", "Hack-Regular"]:
        items.append((f"/usr/share/fonts/{f}.ttf", (FONTS / f"{f}.ttf").read_bytes()))
    items += breeze()
    items.append(("/usr/share/icons/hicolor/index.theme", "[Icon Theme]\nName=Hicolor\nDirectories=scalable/apps,128x128/apps\n\n[scalable/apps]\nSize=128\nMinSize=8\nMaxSize=512\nType=Scalable\nContext=Applications\n\n[128x128/apps]\nSize=128\nType=Threshold\nContext=Applications\n"))
    for f in sorted(icons.iterdir()):
        where = "scalable" if f.suffix == ".svg" else "128x128"
        items.append((f"/usr/share/icons/hicolor/{where}/apps/desk-{f.stem}{f.suffix}", f.read_bytes()))
    for a in apps:
        icon = "desk-" + Path(a["icon"]).stem
        items.append((f"/usr/share/applications/{a['id']}.desktop",
            f"[Desktop Entry]\nType=Application\nName={a['name']}\nComment={a['comment']}\nExec={a['id']} %U\nIcon={icon}\nCategories={a['group']}\nMimeType={a.get('opens', '')}\nNoDisplay={str(a.get('hidden', False)).lower()}\n"))
        if a.get("desk"):
            items.append((f"{HOME}/Desktop/{a['id']}.desktop", (f"/usr/share/applications/{a['id']}.desktop",)))
    for f in ("bracket.scr", "pillow_block.scr") if GNOMON.is_dir() else ():
        items.append((f"{HOME}/Documents/gnomon/{f}", (GNOMON / "examples" / f).read_bytes()))
    items.append((f"{HOME}/.config/kdeglobals", "[General]\nTerminalService=term.desktop\n"))
    ends = "txt md html css js json csv log rs py toml scr png jpg jpeg gif webp avif svg bmp mp3 ogg opus wav flac m4a mp4 webm mov pdf dxf stl zip gz desktop".split()
    globs = [l for l in Path("/usr/share/mime/globs2").read_text().splitlines() if l.rsplit("*.", 1)[-1] in ends and l.count(":") == 2]
    items.append(("/usr/share/mime/globs2", "\n".join(globs) + "\n"))
    items.append(("/etc/passwd", f"guest:x:1000:1000:Guest:{HOME}:/bin/sh\n"))
    items.append((f"{HOME}/.config/caelum/caelum.toml", (HERE / "caelum.toml").read_text()))
    items.append((f"{HOME}/.config/caelum/narrow.toml", (HERE / "narrow.toml").read_text()))
    bundle(OUT / "system.bin", items)
    for f in (WISP / "web").glob("*.js"):
        if f.name in ("wasi.js", "wisp.js"):
            shutil.copy(f, OUT / f.name)
    for f in ["desk.css", "lab.css", "NotoSans-Regular.woff2", "Hack-Regular.woff2", *(p.name for p in HERE.glob("*.js"))]:
        shutil.copy(HERE / f, OUT / f)
    (OUT / "apps.json").write_text(json.dumps(apps, ensure_ascii=False, separators=(",", ":")))
    if GNOMON_WASM.is_file():
        shutil.copy(GNOMON_WASM, OUT / "gnomon.wasm")
    shutil.copytree(icons, OUT / "icons", dirs_exist_ok=True)
    # The first picture, until the living scene is up: the same one, at the nearest hour.
    (OUT / "scenes").mkdir(exist_ok=True)
    stills = max((SITE / "scenes/play").glob("clockkeeper-*"), key=lambda p: p.stat().st_mtime, default=None)
    for hour in (0, 6, 12, 18) if stills else ():
        shutil.copy(stills / f"still-{hour}.avif", OUT / "scenes" / f"{hour}.avif")
    # The scenes that are on the site, the one behind the windows first.
    scenes = []
    for page in sorted((SITE / "scenes/embed").glob("*/index.html"), key=lambda p: p.parent.name != "clock-keeper"):
        text = page.read_text()
        scenes.append({"name": page.parent.name, "title": re.search("<title>(.*?)</title>", text)[1], "card": re.search('og:image" content="https://draconitic.com(.*?)"', text)[1]})
    (OUT / "scenes.json").write_text(json.dumps(scenes, ensure_ascii=False))
    # Every file is asked for with the version it belongs to, so it can be kept for good.
    made = [p for p in sorted(OUT.rglob("*")) if p.is_file() and p.suffix not in (".br", ".zst", ".html")]
    v = "?v=" + hashlib.sha256(b"".join(p.read_bytes() for p in made)).hexdigest()[:10]
    for f in OUT.glob("*.js"):
        f.write_text(re.sub(r"(from '\./[\w-]+\.js)'", rf"\1{v}'", f.read_text()))
    css = OUT / "desk.css"
    css.write_text(css.read_text().replace(".woff2)", f".woff2{v})"))
    (OUT / "index.html").write_text(re.sub(r'(href|src)="([\w-]+\.\w+)"', rf'\1="/computer/\2{v}"', (HERE / "index.html").read_text()))
    print("version", v)

main()
