#!/usr/bin/env bash
# Build on Ubuntu 24.04 (glibc 2.39) from the tested x86_64 binary and TDLib.
set -euo pipefail
umask 022
cd "$(dirname "$0")/.."
[[ $(uname -m) == x86_64 ]]
version=$(awk -F '"' '/^version = "/ { print $2; exit }' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
archive="octogram_${version}_ubuntu24.04_amd64.tar.gz"
image="OctoGram-$version-x86_64.AppImage"
(cd dist && sha256sum "$archive" | grep -Fxf - SHA256SUMS-ubuntu24.04)

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
app="$work/AppDir"
lib="$app/usr/lib/octogram"
doc="$app/usr/share/doc/octogram"
mkdir -p "$work/source" "$doc" "$lib"
tar -C "$work/source" -xzf "dist/$archive"
install -Dm755 "$work/source/octogram" "$app/usr/bin/octogram"
install -Dm755 "$work/source/scripts/session-setup.sh" "$app/usr/bin/octogram-session-setup"
install -m755 "$work/source/lib/libtdjson.so" "$lib/"
cp -R "$work/source"/{README.md,LICENSE,LICENSE_1_0.txt,docs,examples} "$doc/"

# Keep glibc and its loader on the host. Resolve the C++ and TLS dependencies
# locally, without exporting LD_LIBRARY_PATH to the host's gpg, tar or shell.
for soname in libstdc++.so.6 libgcc_s.so.1 libssl.so.3 libcrypto.so.3 libz.so.1; do
    install -m644 "/usr/lib/x86_64-linux-gnu/$soname" "$lib/"
done
for package in libstdc++6 libgcc-s1 libssl3t64 zlib1g; do
    install -m644 "/usr/share/doc/$package/copyright" "$doc/$package.copyright"
done
cp -RL /usr/share/common-licenses "$app/usr/share/"
patchelf --set-rpath '$ORIGIN/../lib/octogram' "$app/usr/bin/octogram"
patchelf --force-rpath --set-rpath '$ORIGIN' "$lib/libtdjson.so"

cat > "$app/AppRun" <<'RUN'
#!/bin/sh
set -eu
bin=${APPDIR:-$(dirname "$0")}/usr/bin
if [ "${1:-}" = session-setup ]; then
    shift
    exec "$bin/octogram-session-setup" "$bin/octogram" "$@"
fi
exec "$bin/octogram" "$@"
RUN
chmod 755 "$app/AppRun"
cat > "$app/octogram.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=OctoGram
Exec=octogram --help
Icon=octogram
Categories=Network;
Terminal=true
NoDisplay=true
DESKTOP
cat > "$app/octogram.svg" <<'ICON'
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <rect width="128" height="128" rx="28" fill="#112b44"/>
  <path fill="#47c7cb" fill-rule="evenodd" d="M46 18h36l28 28v36l-28 28H46L18 82V46zm8 20L38 54v20l16 16h20l16-16V54L74 38z"/>
</svg>
ICON
ln -s octogram.svg "$app/.DirIcon"

# A type-2 AppImage is a self-contained runtime followed by a SquashFS.
# Pin the upstream release and verify it before executing any of its code.
download=(curl --disable --fail --silent --show-error --location --proto '=https'
          --proto-redir '=https' --retry 3 --max-time 120)
"${download[@]}" https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64 -o "$work/runtime"
"${download[@]}" https://raw.githubusercontent.com/AppImage/type2-runtime/20251108/LICENSE -o "$doc/runtime.LICENSE"
printf '%s  %s\n' \
    2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d "$work/runtime" \
    aa154fc9070614bbe7921f89db11efd1dba7a1f3a41685958110e2230f9c0ca1 "$doc/runtime.LICENSE" |
    sha256sum --check
mksquashfs "$app" "$work/payload" -noappend -all-root -no-xattrs -comp zstd -no-progress
cat "$work/runtime" "$work/payload" > "$work/$image"
chmod 755 "$work/$image"

# Exercise the embedded runtime in CI even without a FUSE device.
(
    cd "$work"
    unset XDG_STATE_HOME OCTOGRAM_TDLIB OCTOGRAM_ACCOUNT OCTOGRAM_STATE_DIR APPDIR LD_LIBRARY_PATH
    export HOME="$work/home"
    mkdir -m700 "$HOME"
    "./$image" --appimage-extract >/dev/null
    test -x squashfs-root/usr/bin/octogram-session-setup
    bash -n squashfs-root/usr/bin/octogram-session-setup
    [[ $(./squashfs-root/AppRun --version) == "octogram $version" ]]
    "./$image" --appimage-extract-and-run doctor
    [[ $(./squashfs-root/AppRun token list) == '[]' ]]
)
install -Dm755 "$work/$image" "dist/appimage/$image"
(cd dist/appimage && sha256sum "$image" > SHA256SUMS-appimage)
