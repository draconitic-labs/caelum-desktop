# Caelum

Caelum is a desktop for Linux, written in Rust: the compositor, the panel and its widgets, the launcher, notifications, the lock screen, live wallpapers and the session that starts them all. It behaves like KDE Plasma, down to the same shortcuts, window rules and settings files, and the compositor does no work while nothing on the screen changes.

![Caelum with an atlas of the universe and a file manager open over a picture of a clock tower](docs/desktop.jpg)

**[Try it in your browser](https://draconitic.com/computer).** That page runs the real shell, compiled to WebAssembly from this repository.

## What it does differently

- **An idle desktop stays idle.** While nothing changes on the screen, the compositor doesn't wake at all. The panel's widgets share one sensor reader and one clock tick instead of a timer each.
- **Hidden windows stop drawing.** A window behind another gets one frame a second instead of one per refresh, so a video or game under a full-screen window costs next to nothing.
- **A crash stays small.** The compositor, the shell and the lock screen are separate programs. If the shell dies, your windows stay where they are and the panel comes back. If the lock screen dies, the screen stays locked.
- **It takes over from Plasma as it finds it.** On the first start Caelum reads your Plasma panel, widgets, shortcuts, window rules, monitors, colors and wallpaper into one file, and tells you what it couldn't carry over. KDE's programs and System Settings keep working. Without Plasma it starts with a panel and Plasma's standard shortcuts.

## Install

You need Linux with systemd, PipeWire, polkit and xdg-desktop-portal, a graphics driver with GBM and EGL (Mesa, or NVIDIA's), and Rust 1.96 or newer. Caelum is built and used on Fedora 44. It shares Plasma's helpers for things like network passwords and file choosers, so it is best installed beside Plasma.

On Fedora:

```sh
sudo dnf install git cargo gcc gcc-c++ pkgconf-pkg-config clang-devel libinput-devel libseat-devel systemd-devel mesa-libgbm-devel libxkbcommon-devel pipewire-devel libqalculate libxkbcommon-x11 xorg-x11-server-Xwayland
git clone https://github.com/draconitic-labs/caelum-desktop
cd caelum-desktop
./install.sh
```

On four cores the build takes about 10 minutes and up to 5 GB of memory. `install.sh` puts the programs in `~/.local/bin` and Caelum's service files in your own configuration folder. It needs no root and changes nothing in the session you're in. At the end it prints one `sudo` line that adds Caelum to the login screen. Run it, log out and pick **Caelum**.

If the compositor can't start, you land back on the login screen with your other desktops still listed.

On Debian and Ubuntu the packages are `build-essential pkg-config libclang-dev libinput-dev libseat-dev libudev-dev libgbm-dev libxkbcommon-dev libpipewire-0.3-dev libspa-0.2-dev xwayland`. That list hasn't been tried.

### Look before you log in

```sh
caelum-session --dry-run                 # what a real session would start
caelum-comp --backend winit --socket look &  # an empty desktop in a window
WAYLAND_DISPLAY=look caelum-shell        # its panel, icons and wallpaper
caelum-import                            # the settings it would take from Plasma
```

## Settings

Everything is in `~/.config/caelum/caelum.toml`, and a file only needs the keys it changes. Caelum writes it on the first start. `caelum-import --write` makes it again from Plasma and keeps the old one as `.bak`.

```toml
[idle]
lock_after_minutes = 10
screen_off_after_minutes = 15

[desktop.wallpaper]
kind = "image"
path = "/usr/share/wallpapers/Next/contents/images/1920x1080.png"
fill = "cover"

[[output]]
name = "DP-1"
mode = "2560x1440@143.97"
scale = 1.0

[[panel]]
edge = "bottom"
thickness = 44

[[panel.widget]]
kind = "launcher"

[[panel.widget]]
kind = "window_list"

[[panel.widget]]
kind = "system_tray"

[[panel.widget]]
kind = "clock"

[[shortcut]]
keys = ["Alt+F4"]
action = "close_window"
```

Widgets for the panel: `launcher`, `window_list`, `pager`, `activity_pager`, `system_monitor`, `thermal_monitor`, `catwalk`, `weather`, `system_tray`, `clock`, `show_desktop`, `spacer` and `separator`.

Items for the tray: `volume`, `media`, `network`, `devices`, `notifications`, `clipboard`, `display`, `input_method`, `kdeconnect`, `nordvpn`, `vault`, `weather` and `dwell_clicker`, plus whatever your programs add.

### Wallpapers

Besides a color or a picture, a wallpaper can be a small folder of GLSL shaders that Caelum draws behind your windows, and stops drawing when they cover it. Four come with it: `aurora`, `currents`, `embers` and `horizon`. [AUTHORING.md](crates/caelum-wallpaper/AUTHORING.md) shows how to write one.

## What's here

| Folder | What it is |
|---|---|
| `crates/caelum-session` | Starts everything at login and ends it at logout |
| `crates/caelum-comp` | The compositor, on a patched [Smithay](https://github.com/Smithay/smithay) (`vendor/`) |
| `crates/caelum-shell` | The panel, launcher, tray, notifications and desktop icons, drawn with [wisp](https://github.com/draconitic-labs/wisp) |
| `crates/caelum-lock` | The lock screen |
| `crates/caelum-wallpaper` | Live wallpapers |
| `crates/caelum-portal`, `caelum-screencast` | Screenshots, screen sharing and remote desktop |
| `crates/caelum-polkit` | The password prompt for administrator actions |
| `crates/caelum-kglobalaccel` | Shortcuts that programs register |
| `crates/caelum-config`, `caelum-ipc`, `caelum-msg` | The settings file, the messages between the parts, and a command that sends them |
| `web`, `crates/caelum-web` | The page at [draconitic.com/computer](https://draconitic.com/computer) |
| `proofs` | Lean 4 proofs of rules the code relies on, such as when a hidden window may be skipped. `lean proofs/Comp.lean` checks one |

## Known limits

- The daily machine has an NVIDIA card. AMD and Intel cards go through the same code and have had far less use.
- Fingerprint readers haven't been tried on the lock screen.
- `Cargo.lock` holds the `blocking` crate at 1.6.2, because 1.7.0 wakes twice a second ([blocking#83](https://github.com/smol-rs/blocking/issues/83)). Update single crates with `cargo update -p NAME`.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE). Parts of Caelum follow the source of KDE's KWin and Plasma closely. `vendor/smithay` keeps its MIT license.
