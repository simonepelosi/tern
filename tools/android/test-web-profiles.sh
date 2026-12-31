#!/usr/bin/env bash
# Run against a multi-profile WebView provider on $ANDROID_SERIAL. Install a
# separate instrumentation APK so no Tern data or accounts are ever touched.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/android/env.sh
work=$(mktemp -d)
package=so.stencil.test.webprofiles
trap 'rm -rf "$work"' EXIT
platform=$(ls -d "$ANDROID_HOME"/platforms/android-* | sort -V | tail -1)
tools=$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -1)
source tools/android/deps.sh
dex_deps
cat >"$work/AndroidManifest.xml" <<EOF
<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="$package">
    <uses-sdk android:minSdkVersion="28" android:targetSdkVersion="34" />
    <application />
    <instrumentation android:name="so.stencil.platform.WebProfilesTest" android:targetPackage="$package" />
</manifest>
EOF
mkdir "$work/classes"
javac --release 8 -classpath "$platform/android.jar:$work/webkit.jar" -d "$work/classes" \
	lib/platform/src/android/java/so/stencil/platform/WebProfiles.java tools/android/tests/WebProfilesTest.java
jar cf "$work/test.jar" -C "$work/classes" .
java -cp "$deps/$r8" com.android.tools.r8.D8 --min-api 28 --lib "$platform/android.jar" \
	--output "$work" "$work/test.jar" "$work/webkit.jar" "$deps/$kotlin"
"$tools/aapt2" link -I "$platform/android.jar" --manifest "$work/AndroidManifest.xml" -o "$work/test.apk"
jar uf "$work/test.apk" -C "$work" classes.dex
keytool -genkeypair -keystore "$work/test.jks" -storepass android -keyalg RSA -dname CN=WebProfilesTest
"$tools/apksigner" sign --ks "$work/test.jks" --ks-pass pass:android "$work/test.apk"
adb install -t "$work/test.apk"
trap 'adb uninstall "$package" >/dev/null; rm -rf "$work"' EXIT
for relaunch in false true; do
	adb shell am instrument -w -r -e relaunch "$relaunch" "$package/so.stencil.platform.WebProfilesTest" \
		| tee "$work/result"
	grep -q '^INSTRUMENTATION_CODE: -1' "$work/result"
done
echo 'Android WebView profile isolation, selective clearing and restart cleanup passed'
