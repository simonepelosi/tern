#!/usr/bin/env bash
# Runs the real activity's Java IME dispatch on the host JVM. Its native method
# is deliberately unlinked: reaching that exact JNI boundary must fail with
# UnsatisfiedLinkError, never recursive send calls. No Android framework
# constructors are run. Then what images shared with the app become
# (ReceivedShare): the items a share delivers, their copies' names and the
# share directories.
#
#   tools/android/test-input.sh [PATH_TO_ANDROID_JAR]
#
# Requires JDK 9+ (JAVA_HOME is honored) and an Android SDK platform jar with the
# APIs used by StencilActivity and the classes beside it: Android 16's
# (android-36) or newer, for the live update. Defaults to ANDROID_JAR, else the
# newest installed platform under ANDROID_HOME / ANDROID_SDK_ROOT. Leaves no
# compiled test files. Requires SDK build-tools (AAPT2) and Python 3.11+.
set -euo pipefail
cd "$(dirname "$0")/../.."

if (($# > 1)); then
	echo "usage: tools/android/test-input.sh [PATH_TO_ANDROID_JAR]" >&2
	exit 2
fi
android_jar=${1:-${ANDROID_JAR:-}}
sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-/opt/homebrew/share/android-commandlinetools}}
if [[ -z $android_jar ]]; then
	platform=$(ls -d "$sdk"/platforms/android-* | sort -V | tail -1)
	android_jar=$platform/android.jar
fi
if [[ ! -f $android_jar ]]; then
	echo "test-input.sh: Android SDK jar not found: $android_jar" >&2
	exit 1
fi
java=${JAVA_HOME:+$JAVA_HOME/bin/}java
javac=${JAVA_HOME:+$JAVA_HOME/bin/}javac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

tools=$(ls -d "$sdk"/build-tools/* | sort -V | tail -1)
python3 tools/android/notification-resources.py "$work/res"
cat >"$work/AndroidManifest.xml" <<'EOF'
<manifest package="so.stencil.platform" />
EOF
"$tools/aapt2" compile --dir "$work/res" -o "$work/res.zip"
"$tools/aapt2" link --java "$work" -o "$work/test.apk" -I "$android_jar" \
	--manifest "$work/AndroidManifest.xml" "$work/res.zip"

# Compile the unchanged production activity against the real SDK, with Java 8
# language/API compatibility like the APK build; the host JDK supplies java.*.
tools/android/file-media.sh "$work"
source tools/android/deps.sh
"$javac" --release 8 -classpath "$android_jar:$work/webkit.jar" -d "$work" \
	$(find lib/platform/src/android/java -name '*.java') \
	"$work/so/stencil/platform/FileMediaCatalog.java" \
	"$work/so/stencil/platform/R.java" tools/android/tests/StencilActivityDispatchTest.java \
	tools/android/tests/ReceivedShareTest.java
"$java" -Xss512k -classpath "$work:$android_jar:$work/webkit.jar" \
	so.stencil.platform.StencilActivityDispatchTest
"$java" -classpath "$work:$android_jar" so.stencil.platform.ReceivedShareTest
