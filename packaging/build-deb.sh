#!/bin/bash
# SPDX-License-Identifier: MIT
# Builds the armhf package on a Debian amd64 machine. Do not build on the Pomera.
# Needs: rustup target add armv7-unknown-linux-gnueabihf; apt install gcc-arm-linux-gnueabihf dpkg-dev
set -euo pipefail
umask 022
cd "$(dirname "$0")/.."
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
TARGET=${TARGET:-armv7-unknown-linux-gnueabihf}
ARCH=${ARCH:-armhf}
export PATH=$HOME/.cargo/bin:$PATH
export RUSTFLAGS="--remap-path-prefix=$PWD=/src --remap-path-prefix=$HOME/.cargo/registry/src=/cargo --remap-path-prefix=$HOME=/build"
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(stat -c %Y CHANGELOG.md)}
cargo build --release --locked --target "$TARGET"
R=target/deb/root
rm -rf target/deb && mkdir -p "$R/DEBIAN"
install -Dm755 "target/$TARGET/release/pomera-rtpmidi" "$R/usr/bin/pomera-rtpmidi"
install -Dm644 packaging/pomera-rtpmidi.service "$R/usr/lib/systemd/system/pomera-rtpmidi.service"
for verb in on off; do install -m644 "packaging/pomera-rtpmidi-$verb.service" "$R/usr/lib/systemd/system/"; done
install -Dm644 packaging/pomera-rtpmidi.rules "$R/usr/share/polkit-1/rules.d/pomera-rtpmidi.rules"
install -d "$R/usr/lib/sysusers.d" "$R/usr/lib/systemd/system-preset"
# Without this, the first boot of a freshly written SD image could enable the service.
echo "disable pomera-rtpmidi.service" > "$R/usr/lib/systemd/system-preset/80-pomera-rtpmidi.preset"
echo 'u pomera-rtpmidi - "RTP-MIDI receiver" /nonexistent' > "$R/usr/lib/sysusers.d/pomera-rtpmidi.conf"
D=$R/usr/share/doc/pomera-rtpmidi; mkdir -p "$D"
install -m644 README.md TERMS.md "$D/"
gzip -9nc CHANGELOG.md > "$D/changelog.gz"
{ echo "pomera-rtpmidi: https://github.com/yasoteien/pomera-rtpmidi"; echo; cat LICENSE; echo; echo "The libc crate (https://github.com/rust-lang/libc), used under the MIT license:"; echo; cat packaging/LICENSE-libc-crate; } > "$D/copyright"
chmod 644 "$D"/*
cat > "$R/DEBIAN/control" <<CONTROL
Package: pomera-rtpmidi
Version: $VERSION
Architecture: $ARCH
Maintainer: yasoteien <263659156+yasoteien@users.noreply.github.com>
Installed-Size: $(du -sk "$R/usr" | cut -f1)
Depends: libc6 (>= 2.39), network-manager, systemd
Recommends: polkitd
Section: sound
Priority: optional
Homepage: https://github.com/yasoteien/pomera-rtpmidi
Description: RTP-MIDI receiver for the Pomera DM250
 Plays MIDI that arrives over the network (RTP-MIDI, also called network
 MIDI) on the USB MIDI outputs of the Pomera. It is off after installation
 and opens no port until "pomera-rtpmidi on" is run. It then works only on
 the network where it was turned on.
CONTROL
cat > "$R/DEBIAN/postinst" <<'SH'
#!/bin/sh
set -e
[ "$1" != configure ] || systemd-sysusers /usr/lib/sysusers.d/pomera-rtpmidi.conf
if [ "$1" = configure ] && [ -d /run/systemd/system ]; then
	systemctl daemon-reload || true
	# Off by default. After an upgrade, a running receiver continues with the new version.
	systemctl try-restart pomera-rtpmidi.service || true
fi
SH
cat > "$R/DEBIAN/prerm" <<'SH'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
	if [ -d /run/systemd/system ]; then systemctl disable --now --quiet pomera-rtpmidi.service || true
	else rm -f /etc/systemd/system/multi-user.target.wants/pomera-rtpmidi.service; fi
fi
SH
cat > "$R/DEBIAN/postrm" <<'SH'
#!/bin/sh
set -e
[ ! -d /run/systemd/system ] || systemctl daemon-reload || true
if [ "$1" = purge ]; then
	rm -rf /etc/pomera-rtpmidi /var/lib/pomera-rtpmidi
fi
SH
chmod 755 "$R/DEBIAN/"{postinst,prerm,postrm}
OUT=target/deb/pomera-rtpmidi_${VERSION}_${ARCH}.deb
dpkg-deb --root-owner-group -Zxz --build "$R" "$OUT" >/dev/null
dpkg-deb -c "$OUT" | awk '{print $1, $2, $5, $6}'
sha256sum "$OUT"
