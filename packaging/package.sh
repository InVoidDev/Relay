#!/usr/bin/env bash
# Packs a finished build: package.sh linux|windows|macos VERSION OUTPUT PROGRAM
# VERSION is that of the release, such as 0.1.0-alpha.1. Expects THIRD-PARTY.txt,
# see notices.py, in OUTPUT and removes it from there.
set -euo pipefail
system=$1 version=$2 out=$(cd "$3" && pwd) program=$4
here=$(cd "$(dirname "$0")" && pwd) assets=$here/../assets
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
notices=$out/THIRD-PARTY.txt

case $system in
linux)
    # The tree of a prefix such as /usr or ~/.local.
    tree=$work/tree
    install -Dm755 "$program" "$tree/bin/relay"
    install -Dm644 "$here/linux/relay.desktop" "$tree/share/applications/relay.desktop"
    install -Dm644 "$assets/relay-icon.svg" "$tree/share/icons/hicolor/scalable/apps/relay.svg"
    install -Dm644 "$assets/relay-256.png" "$tree/share/icons/hicolor/256x256/apps/relay.png"
    install -Dm644 "$notices" "$tree/share/doc/relay/THIRD-PARTY.txt"
    install -Dm644 "$here/../LICENSE" "$tree/share/doc/relay/LICENSE"
    pack() { tar --owner=0 --group=0 --numeric-owner --sort=name -C "$1" -czf "$2" "${@:3}"; }
    mkdir "$work/tar" && cp -r "$tree" "$work/tar/relay-$version"
    pack "$work/tar" "$out/relay-$version-linux-x86_64.tar.gz" "relay-$version"

    # A Debian package is an `ar` archive of two such files.
    mkdir -p "$work/deb/usr" "$work/control"
    cp -r "$tree/." "$work/deb/usr"
    cat > "$work/control/control" <<EOF
Package: relay-editor
Version: ${version/-/\~}
Architecture: amd64
Maintainer: InVoidDev <InVoidDev@users.noreply.github.com>
Installed-Size: $(du -sk "$work/deb" | cut -f1)
Depends: libc6 (>= 2.28), libgcc-s1 | libgcc1, libdbus-1-3, libegl1, libgl1, libxkbcommon0, libxkbcommon-x11-0, libx11-xcb1, libxcursor1, libxi6, libwayland-client0, libwayland-egl1
Recommends: git, openssh-client
Suggests: chromium, texlive-latex-base, bubblewrap
Section: editors
Priority: optional
Homepage: https://github.com/InVoidDev/Relay
Description: fast, native, remote-first text editor
 Relay edits files on this computer and on any number of SSH servers at once.
 Nothing has to be installed on the servers.
EOF
    (cd "$work/deb" && find usr -type f -exec md5sum {} +) > "$work/control/md5sums"
    pack "$work/control" "$work/control.tar.gz" ./control ./md5sums
    pack "$work/deb" "$work/data.tar.gz" ./usr
    echo 2.0 > "$work/debian-binary"
    rm -f "$out/relay-$version-linux-amd64.deb"
    (cd "$work" && ar rcD "$out/relay-$version-linux-amd64.deb" debian-binary control.tar.gz data.tar.gz)
    ;;
windows)
    folder=$work/relay-$version
    mkdir "$folder"
    cp "$program" "$folder/relay.exe"
    cp "$notices" "$folder/THIRD-PARTY.txt"
    cp "$here/../LICENSE" "$folder/LICENSE.txt"
    rm -f "$out/relay-$version-windows-x86_64.zip"
    (cd "$work" && 7z a -tzip -mx=9 -bso0 "$(cygpath -w "$out")\\relay-$version-windows-x86_64.zip" "relay-$version")
    ;;
macos)
    app=$work/image/Relay.app
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    install -m755 "$program" "$app/Contents/MacOS/relay"
    cp "$assets/relay.icns" "$notices" "$here/../LICENSE" "$app/Contents/Resources/"
    # The numbers may not say that it is an alpha.
    sed -e "s/@NUMBER@/${version%%-*}/" -e "s/@MACOS@/${MACOSX_DEPLOYMENT_TARGET:?}/" "$here/macos/Info.plist" > "$app/Contents/Info.plist"
    plutil -lint "$app/Contents/Info.plist"
    # Signed by nobody in particular, without which Apple Silicon runs nothing.
    codesign --force --sign - --timestamp=none "$app"
    codesign --verify --strict --verbose "$app"
    ln -s /Applications "$work/image/Applications"
    hdiutil create -quiet -volname "Relay" -srcfolder "$work/image" -fs HFS+ -format UDZO -ov "$out/relay-$version-macos-universal.dmg"
    ;;
*) echo "unknown system $system" >&2; exit 2 ;;
esac
rm "$notices"
ls -l "$out"
