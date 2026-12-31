#!/usr/bin/env bash
# Replays keyboards' input connection calls (SwiftKey's, Gboard's) into the
# real activity's input connections on a running emulator or device, whose
# framework supplies BaseInputConnection and the editable text: the activity's
# Java runs under app_process, its nativeEdit answered by a simulated native
# field (tests/ImeReplayTest.java, tests/ime_replay.c) that reports back the
# way native code does. No APK is installed and no app process is touched.
#
#   tools/android/test-ime.sh
#
# Requires the Android SDK, NDK and JDK (tools/android/env.sh), an Android
# 16 (android-36) platform and one booted arm64 emulator or device on adb
# ($ANDROID_SERIAL picks one). Leaves no files behind, on the host or the device.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/android/env.sh

if (($#)); then
	echo "usage: tools/android/test-ime.sh" >&2
	exit 2
fi
platform=$(ls -d "$ANDROID_HOME"/platforms/android-* | sort -V | tail -1)
android_jar=$platform/android.jar
tools=$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -1)
work=$(mktemp -d)
remote=/data/local/tmp/stencil-ime-test
trap 'rm -rf "$work"; adb shell rm -rf "$remote" >/dev/null 2>&1 || true' EXIT

python3 tools/android/notification-resources.py "$work/res"
cat >"$work/AndroidManifest.xml" <<'EOF'
<manifest package="so.stencil.platform" />
EOF
"$tools/aapt2" compile --dir "$work/res" -o "$work/res.zip"
"$tools/aapt2" link --java "$work" -o "$work/test.apk" -I "$android_jar" \
	--manifest "$work/AndroidManifest.xml" "$work/res.zip"

# The unchanged production activity, with Java 8 compatibility like the APK.
mkdir "$work/classes"
tools/android/file-media.sh "$work"
source tools/android/deps.sh
javac --release 8 -classpath "$android_jar:$work/webkit.jar" -d "$work/classes" \
	$(find lib/platform/src/android/java -name '*.java') \
	"$work/so/stencil/platform/FileMediaCatalog.java" \
	"$work/so/stencil/platform/R.java" tools/android/tests/ImeReplayTest.java
"$tools/d8" --min-api 28 --lib "$android_jar" --output "$work" \
	"$work/webkit.jar" $(find "$work/classes" -name '*.class')
"$CC_aarch64_linux_android" -shared -fPIC -o "$work/libimereplay.so" \
	tools/android/tests/ime_replay.c

adb shell mkdir -p "$remote" >/dev/null
adb push "$work/classes.dex" "$work/libimereplay.so" "$remote/" >/dev/null
adb shell "CLASSPATH=$remote/classes.dex app_process / so.stencil.platform.ImeReplayTest $remote/libimereplay.so"
