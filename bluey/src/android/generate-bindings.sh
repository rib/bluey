#!/bin/sh
# Regenerate the bindings after changing the Java bridge.
set -eu
cd "$(dirname "$0")"

case ${1-} in
    ''|--check) ;;
    *) echo "Usage: $0 [--check]" >&2; exit 2 ;;
esac

sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:?Set ANDROID_HOME to your Android SDK}}
android_jar="$sdk/platforms/android-36/android.jar"
test -f "$android_jar" || { echo "Missing $android_jar" >&2; exit 1; }

jbindgen=${JBINDGEN:-jbindgen}
version=0.2.0
if [ -z "${JBINDGEN:-}" ] && [ "$("$jbindgen" --version 2>/dev/null)" != "jbindgen $version" ]; then
    echo "Install jbindgen with 'cargo install jbindgen --version $version --locked' or set JBINDGEN to a local build." >&2
    exit 1
fi

tmpdir=$(mktemp -d)
trap 'rm -r "$tmpdir"' EXIT
tmp="$tmpdir/bindings.rs"
"$jbindgen" annotations -o "$tmpdir" >/dev/null
package=io.github.bluey_project.bluey
"$jbindgen" java \
    --classpath "$android_jar" --classpath "$tmpdir" \
    --root crate::android::bindings \
    --pattern "$package.BleSession" --pattern "$package.BleDevice" \
    --type-map 'unsafe crate::android::AndroidSessionHandle=>long' \
    --type-map 'crate::android::GattService=>android.bluetooth.BluetoothGattService' \
    --type-map 'crate::android::GattCharacteristic=>android.bluetooth.BluetoothGattCharacteristic' \
    --type-map 'crate::android::GattDescriptor=>android.bluetooth.BluetoothGattDescriptor' \
    --type-map 'crate::android::ScanResult=>android.bluetooth.le.ScanResult' \
    -o "$tmp" ../java/src/main/java/io/github/bluey_project/bluey/*.java
test -s "$tmp"
rustfmt --edition 2021 --config-path ../../../rustfmt.toml "$tmp"

if [ "${1-}" = --check ]; then
    diff -u bindings.rs "$tmp"
else
    cp "$tmp" bindings.rs
fi
