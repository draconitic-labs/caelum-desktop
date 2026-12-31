#!/bin/sh
# Installs Caelum for the current user, without root: binaries, systemd user
# units and the portal configuration. Ends by printing the one command that
# needs root: copying the session file to where the login screen looks.
#
#   ./install.sh                 build (release) and install into ~/.local
#   PREFIX=/opt/caelum ./install.sh
#   SKIP_BUILD=1 ./install.sh    install what is already built
#
# Nothing here starts, enables or reloads anything in the running session;
# the user manager loads the units when a Caelum session first starts them.
# Every unit is Caelum's own and runs only in a Caelum session; nothing here
# changes a unit or file of another session (Plasma, Sway, Xfce).
set -eu

here=$(cd "$(dirname "$0")" && pwd)
PREFIX=${PREFIX:-$HOME/.local}
BINDIR=$PREFIX/bin
CONFIG=${XDG_CONFIG_HOME:-$HOME/.config}
DATA=${XDG_DATA_HOME:-$HOME/.local/share}
UNITDIR=$CONFIG/systemd/user
PORTALDIR=$CONFIG/xdg-desktop-portal
SHAREDIR=$DATA/caelum
TARGET=${CARGO_TARGET_DIR:-$here/target}

if [ -z "${SKIP_BUILD:-}" ]; then
    (cd "$here" && ${CARGO:-cargo} build --release --workspace)
fi

installed=""
missing=""
for bin in caelum-session caelum-comp caelum-shell caelum-lock caelum-polkit caelum-portal caelum-import caelum-msg caelum-qalc caelum-kglobalaccel caelum-wallpaper; do
    if [ -x "$TARGET/release/$bin" ]; then
        install -Dm755 "$TARGET/release/$bin" "$BINDIR/$bin"
        installed="$installed $bin"
    else
        missing="$missing $bin"
    fi
done

# Preloaded into the file indexer by caelum-baloo.service, which runs without
# it too. Replaced by rename: a running indexer has it mapped.
lib=$TARGET/release/libcaelum_baloo.so
if [ -f "$lib" ]; then
    install -Dm755 "$lib" "$SHAREDIR/libcaelum_baloo.so.tmp"
    mv "$SHAREDIR/libcaelum_baloo.so.tmp" "$SHAREDIR/libcaelum_baloo.so"
fi

render() { # template destination
    mkdir -p "$(dirname "$2")"
    sed -e "s|@BINDIR@|$BINDIR|g" -e "s|@SHAREDIR@|$SHAREDIR|g" "$1" > "$2.tmp"
    chmod 644 "$2.tmp"
    mv "$2.tmp" "$2"
}

for unit in "$here"/data/systemd/*; do
    render "$unit" "$UNITDIR/$(basename "$unit")"
done
# Earlier installs put a drop-in on Plasma's portal unit, which changed that
# unit in every session; caelum-portal-kde.service does its job now.
old_dropin=$UNITDIR/plasma-xdg-desktop-portal-kde.service.d/caelum.conf
if [ -f "$old_dropin" ]; then
    rm "$old_dropin"
    rmdir "$(dirname "$old_dropin")" 2>/dev/null || true
fi
# xdg-desktop-portal reads ~/.config/xdg-desktop-portal first, and a
# caelum-portals.conf there applies only while XDG_CURRENT_DESKTOP names Caelum.
install -Dm644 "$here/data/caelum-portals.conf" "$PORTALDIR/caelum-portals.conf"
render "$here/data/caelum.desktop" "$SHAREDIR/caelum.desktop"
# kded6's module policy under Caelum (read through caelum-kded.service only).
install -Dm644 "$here/data/kded/kded5rc" "$SHAREDIR/kded/kded5rc"
# The portal backend, D-Bus activated (its unit only runs in a Caelum session).
install -Dm644 "$here/data/portal/caelum.portal" "$DATA/xdg-desktop-portal/portals/caelum.portal"
render "$here/data/portal/org.freedesktop.impl.portal.desktop.caelum.service" \
       "$DATA/dbus-1/services/org.freedesktop.impl.portal.desktop.caelum.service"
# The wallpaper engine's example packages and its authoring guide, where
# `caelum-wallpaper list` and a bare package name look.
wallpapers=$here/crates/caelum-wallpaper/wallpapers
for f in "$wallpapers"/*/*; do
    install -Dm644 "$f" "$SHAREDIR/wallpapers/${f#"$wallpapers"/}"
done
install -Dm644 "$here/crates/caelum-wallpaper/AUTHORING.md" "$SHAREDIR/wallpapers/AUTHORING.md"

echo "Installed into $BINDIR:${installed:- nothing}"
[ -z "$missing" ] || echo "Not built (skipped):$missing"
echo "Units: $UNITDIR   Portal config: $PORTALDIR/caelum-portals.conf"
echo
case $BINDIR in
*[[:space:]]*)
    # Plasma Login Manager runs Exec through `exec $@`, split at spaces.
    echo "$BINDIR has a space, so the login screen could not start"
    echo "caelum-session from there. Install with a PREFIX without spaces."
    exit 1
    ;;
esac
echo "One step needs root. To offer Caelum on the login screen, run once:"
echo
echo "    sudo install -Dm644 $SHAREDIR/caelum.desktop /usr/share/wayland-sessions/caelum.desktop"
