#!/usr/bin/env bash
# Exercise the real tar and dpkg-deb stages without compiling the desktop.
set -euo pipefail
cd "$(dirname "$0")/../.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export PATH="$work:$PATH" CARGO_TARGET_DIR="$work/custom target"

cat > "$work/cargo" <<'STUB'
#!/usr/bin/env bash
set -eu
while [[ $1 != --target-dir ]]; do shift; done
[[ $2 == "$CARGO_TARGET_DIR" ]] || exit 1
mkdir -p "$2/release"
cp /bin/true "$2/release/flick"
STUB
cat > "$work/dpkg" <<'STUB'
#!/usr/bin/env bash
case "$2" in
  */libdvdnav.so.*|*/libbluray.so.*) exit 1 ;;
esac
exec /usr/bin/dpkg "$@"
STUB
chmod +x "$work/cargo" "$work/dpkg"

bash scripts/package-linux.sh --output-dir "$work/out"
tar -xzf "$work"/out/Flick-*.tar.gz -C "$work"
deb=("$work"/out/flick_*.deb)
dpkg-deb -x "${deb[0]}" "$work/deb"
dpkg-deb -f "${deb[0]}" Depends | grep -F 'libdvdnav4, libbluray3 | libbluray2'
cmp /bin/true "$work/Flick/flick"
cmp /bin/true "$work/deb/usr/bin/flick"
for notice in THIRD_PARTY_NOTICES.md {Inter,Geist}-OFL.txt {Hugeicons,Lucide,Phosphor,PostHog-Icons,PostHog}-LICENSE.txt; do
  test -s "$work/Flick/licenses/$notice"
  cmp "$work/Flick/licenses/$notice" "$work/deb/usr/share/doc/flick/$notice"
done
