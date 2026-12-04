#!/bin/sh
# Builds build/tokencode.apk. Needs ANDROID_HOME with build-tools, a platform and an NDK, plus the Rust target
# aarch64-linux-android.
set -eu
cd "$(dirname "$0")"
SDK=${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}
BT=$(ls -d "$SDK"/build-tools/* | sort -V | tail -1)
JAR=$(ls -d "$SDK"/platforms/android-* | sort -V | tail -1)/android.jar
NDK=$(ls -d "$SDK"/ndk/* | sort -V | tail -1)
TC=$(ls -d "$NDK"/toolchains/llvm/prebuilt/*/bin)
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' ../../Cargo.toml | head -1)

export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TC/aarch64-linux-android26-clang"
export CC_aarch64_linux_android="$TC/aarch64-linux-android26-clang" AR_aarch64_linux_android="$TC/llvm-ar"
(cd ../.. && cargo build --release --target aarch64-linux-android ${CARGO_JOBS:+-j"$CARGO_JOBS"})

# A build signed with the throwaway key is a debug build.
[ -n "${TOKENCODE_KEYSTORE:-}" ] || DEBUGGABLE=1
rm -rf build/stage && mkdir -p build/stage/gen build/stage/classes build/stage/apk/lib/arm64-v8a
"$BT/aapt2" compile --dir res -o build/stage/res.zip
"$BT/aapt2" link -I "$JAR" --manifest AndroidManifest.xml --java build/stage/gen -o build/stage/base.apk \
    ${DEBUGGABLE:+--debug-mode} --min-sdk-version 26 --target-sdk-version 33 --version-code 1 --version-name "$VERSION" build/stage/res.zip
javac -source 11 -target 11 -Xlint:-options -cp "$JAR" -d build/stage/classes $(find java build/stage/gen -name '*.java')
"$BT/d8" --release --min-api 26 --lib "$JAR" --output build/stage/apk $(find build/stage/classes -name '*.class')
cp ../../target/aarch64-linux-android/release/tokencode build/stage/apk/lib/arm64-v8a/libtokencode.so
cp build/stage/base.apk build/stage/unsigned.apk
jar uf build/stage/unsigned.apk -C build/stage/apk classes.dex -C build/stage/apk lib
"$BT/zipalign" -f -p 4 build/stage/unsigned.apk build/stage/aligned.apk
KEY=${TOKENCODE_KEYSTORE:-build/debug.keystore}
PASS=${TOKENCODE_KEYSTORE_PASS:-android}
[ -f "$KEY" ] || keytool -genkeypair -keystore "$KEY" -storepass "$PASS" -keypass "$PASS" -alias tokencode \
    -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=TokenCode debug" >/dev/null 2>&1
"$BT/apksigner" sign --ks "$KEY" --ks-pass "pass:$PASS" --out build/tokencode.apk build/stage/aligned.apk
ls -l build/tokencode.apk
