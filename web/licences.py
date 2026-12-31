#!/usr/bin/env python3
"""licences.py OUT.txt: the notices of everything in the page that others made."""
import json, subprocess, sys
from pathlib import Path

ROOT = Path(__file__).parents[1]
tree = subprocess.run(["cargo", "tree", "-p", "caelum-web", "--target", "wasm32-wasip1", "-e", "normal", "--prefix", "none", "--format", "{p}|{l}|{r}"], cwd=ROOT, capture_output=True, text=True, check=True).stdout
meta = json.loads(subprocess.run(["cargo", "metadata", "--format-version", "1", "--filter-platform", "wasm32-wasip1"], cwd=ROOT, capture_output=True, text=True, check=True).stdout)
where = {(p["name"], p["version"]): Path(p["manifest_path"]).parent for p in meta["packages"] if p["source"]}
texts, plain = {}, []
for line in sorted(set(tree.splitlines())):
    who, licence, home = (line.replace(" (*)", "") + "||").split("|")[:3]
    name, version = who.split()[0], who.split()[1].lstrip("v")
    folder = where.get((name, version))
    if not folder:
        continue
    plain.append(f"{name} {version}  {licence}  {home}")
    for f in sorted(folder.iterdir()):
        if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT")):
            texts.setdefault(f.read_text(errors="replace").strip(), []).append(f"{name} {version}")
fonts = [("Noto Sans", "/usr/share/licenses/google-noto-fonts-common/LICENSE"), ("GNU LGPL 3", "/usr/share/licenses/kf6-breeze-icons/COPYING.LIB"), ("Hack", "/usr/share/licenses/source-foundry-hack-fonts/LICENSE.md"), ("Breeze icons, from KDE", "/usr/share/licenses/breeze-icon-theme/COPYING-ICONS")]
out = ["Icons in the menus and panel: Breeze, by the KDE Visual Design Group, LGPL 3 or later, https://invent.kde.org/frameworks/breeze-icons", "Fonts: Noto Sans (SIL Open Font License 1.1), Hack (MIT and Bitstream Vera)", "", "Rust libraries:", *plain, ""]
for name, path in fonts:
    p = Path(path)
    if p.exists():
        texts.setdefault(p.read_text(errors="replace").strip(), []).append(name)
    else:
        print("no notice at", path)
for text, names in texts.items():
    out += ["=" * 78, ", ".join(names), "", text, ""]
Path(sys.argv[1]).write_text("\n".join(out))
print(len(plain), "libraries,", len(texts), "notices")
