#!/usr/bin/env bash
# Package the same tested static executable as the release archive.
set -euo pipefail
umask 022
version=$1 arch=$2 bin=$3 out=$4
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
case "$arch" in
    x86_64) deb_arch=amd64 ;;
    aarch64) deb_arch=arm64 ;;
    *) echo "Unsupported architecture: $arch" >&2; exit 1 ;;
esac

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
deb="pxsh_${version}-1_${deb_arch}.deb"
rpm="pxsh-$version-1.$arch.rpm"
root="$tmp/root"
mkdir -p "$root/DEBIAN" "$root/usr/share/man/man1" "$tmp/unrpm"
install -Dm755 "$bin" "$root/usr/bin/pxsh"
install -Dm644 LICENSE "$root/usr/share/doc/pxsh/copyright"
gzip -9n < man/pxsh.1 > "$root/usr/share/man/man1/pxsh.1.gz"
cat > "$root/DEBIAN/control" <<EOF
Package: pxsh
Version: $version-1
Architecture: $deb_arch
Section: net
Priority: optional
Maintainer: SunSi12138 <SunSi12138@users.noreply.github.com>
Homepage: https://github.com/SunSi12138/pxsh
Depends: bash, openssh-client
Description: per-terminal SSH sessions and remote Bash forwarding
 Switch between SSH hosts or forward Bash calls from local programs.
EOF
dpkg-deb --build --root-owner-group "$root" "$tmp/$deb"

cat > "$tmp/pxsh.spec" <<EOF
# Preserve the archive's exact executable and precompressed man page.
%global __os_install_post %{nil}
%global _build_id_links none
Name: pxsh
Version: $version
Release: 1
Summary: Per-terminal SSH sessions and remote Bash forwarding
License: MIT
URL: https://github.com/SunSi12138/pxsh
Requires: bash, openssh-clients

%description
Switch between SSH hosts or forward Bash calls from local programs.

%install
cp -a "%{_topdir}/root/usr" "%{buildroot}/"
mkdir -p "%{buildroot}/usr/share/licenses/pxsh"
mv "%{buildroot}/usr/share/doc/pxsh/copyright" "%{buildroot}/usr/share/licenses/pxsh/LICENSE"

%files
/usr/bin/pxsh
/usr/share/man/man1/pxsh.1.gz
%license /usr/share/licenses/pxsh/LICENSE
EOF
rpmbuild -bb --target "$arch" --define "_topdir $tmp" --define "_tmppath $tmp" "$tmp/pxsh.spec"

dpkg-deb -x "$tmp/$deb" "$tmp/undeb"
rpm2cpio "$tmp/RPMS/$arch/$rpm" | (cd "$tmp/unrpm" && cpio -idm --quiet)
for dir in "$tmp/undeb" "$tmp/unrpm"; do
    test -x "$dir/usr/bin/pxsh"
    cmp "$bin" "$dir/usr/bin/pxsh"
    gzip -dc "$dir/usr/share/man/man1/pxsh.1.gz" | cmp man/pxsh.1 -
done
cmp LICENSE "$tmp/undeb/usr/share/doc/pxsh/copyright"
cmp LICENSE "$tmp/unrpm/usr/share/licenses/pxsh/LICENSE"
mkdir -p "$out"
mv "$tmp/$deb" "$tmp/RPMS/$arch/$rpm" "$out/"
