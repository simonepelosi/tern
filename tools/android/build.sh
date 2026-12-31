#!/usr/bin/env bash
# Builds Tern for Android and packages target/android/Tern.apk.
#
#   tools/android/build.sh [--release | --profile NAME] [--debuggable]
#                          [--target TRIPLE] [-- CARGO_ARGS...]
#
# --target picks the ABI: aarch64-linux-android (the default; phones and the
# Apple Silicon emulator, lib/arm64-v8a) or x86_64-linux-android (Chromebooks
# and the x86_64 emulator, lib/x86_64). cargo builds
# tern's library as a cdylib (its `android_main` is the activity's
# entry point) with the NDK's clang (tools/android/env.sh), in the dev
# profile, --release's or the one named (releases build `ci`,
# tools/build/package-tern.sh), handing it CARGO_ARGS. aapt2 links the
# manifest and the launcher and notification icons against the platform's
# android.jar, the stripped library goes in as lib/ABI/libtern.so beside
# the NDK's libc++_shared.so (profiles but dev strip its symbol table too,
# keeping the dynamic symbols the loader needs; the unstripped library stays
# at target/TRIPLE/PROFILE/libtern.so for
# llvm-symbolizer). javac builds stencil-platform's Java (the NativeActivity
# subclass with its IME editor and launch-screen gate, its notifications and
# their receiver, and the live update, which uses Android 16's API: the
# platform must be android-36 or newer). A pinned D8 packages it with
# rustls-platform-verifier's Android trust manager and its Kotlin runtime into
# classes.dex. Android maps the uncompressed libraries directly from the signed
# APK: both their ELF load segments and their ZIP offsets support 16 KiB pages.
# LICENSE and THIRD-PARTY-NOTICES.txt go in as assets/; the build fails
# without them.
#
# The manifest's version is $TERN_VERSION (the release, as package-tern.sh
# sets it), else the workspace's; its version code MAJOR*10000+MINOR*100+PATCH.
# Android installs an update only over an app signed with the same key: with
# $TERN_ANDROID_KEYSTORE (a keystore holding one key, Tern's release key;
# $TERN_ANDROID_KEYSTORE_PASSWORD unlocks both) the APK is signed with it,
# otherwise with the debug keystore (made on first use, as Android Studio
# does).
#
# --debuggable marks the APK debuggable, for a developer's own phone: `adb
# shell run-as so.stencil.tern` reads the app's files (its logs and
# profiles), simpleperf profiles it, and the app takes its command line and
# environment from system properties (stencil-platform's android::init):
#   adb shell setprop debug.tern.args '--control 7878'
#   adb shell setprop debug.tern.env 'STENCIL_PERF=1'
#   adb forward tcp:7878 tcp:7878    # then: tern ctl --control 7878 perf
# Never with the release key.
#
# With $TERN_ANDROID_GOOGLE_SERVICES (the google-services.json of a Firebase
# project with an Android app for Tern's package; read with jq) the APK takes
# pushed notifications: Firebase Cloud Messaging's pinned libraries go into
# classes.dex, their resources and R classes into the APK, the manifest keeps
# its PUSH blocks, StencilMessagingService is built, and the project's ids
# become the string resources Firebase sets itself up from. Without it the APK
# has none of these and the app is told the build has no push service.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/android/env.sh

# $profile is Cargo's output directory: dev builds into debug.
profile=debug
flags=()
cargo_args=()
debuggable=()
target=aarch64-linux-android
while (($#)); do
	case $1 in
	--release) profile=release flags=(--release) ;;
	--profile)
		if [[ -z ${2:-} ]]; then
			echo "build.sh: --profile needs a name" >&2
			exit 2
		fi
		profile=$2 flags=(--profile "$2")
		[[ $profile == dev ]] && profile=debug
		shift
		;;
	--debuggable) debuggable=(--debug-mode) ;;
	--target)
		target=${2:-}
		shift
		;;
	--)
		shift
		cargo_args=("$@")
		break
		;;
	*) echo "build.sh: unknown argument $1" >&2; exit 2 ;;
	esac
	shift
done
strip=--strip-all
[[ $profile == debug ]] && strip=--strip-debug
if [[ -n ${TERN_ANDROID_KEYSTORE:-} ]]; then
	: "${TERN_ANDROID_KEYSTORE_PASSWORD:?is unset: TERN_ANDROID_KEYSTORE needs its password}"
	export TERN_ANDROID_KEYSTORE_PASSWORD
fi
if [[ -n ${TERN_ANDROID_KEYSTORE:-} && ${#debuggable[@]} -gt 0 ]]; then
	echo "build.sh: --debuggable is for debug-signed builds, not TERN_ANDROID_KEYSTORE's" >&2
	exit 2
fi
# The Firebase project's ids, as the string resources firebase-common 21 reads
# (FirebaseOptions.fromResource): the app id (without one Firebase stays off),
# and the API key, project id and sender id a registration needs. Its
# firebase_database_url, ga_trackingId and google_storage_bucket are for
# products Tern does not use. Empty without push.
push_strings=
if [[ -n ${TERN_ANDROID_GOOGLE_SERVICES:-} ]]; then
	package=$(sed -n 's/^ *package="\(.*\)"$/\1/p' tools/android/AndroidManifest.xml)
	if ! push_strings=$(jq -er --arg package "$package" '
		([.client[] | select(.client_info.android_client_info.package_name == $package)][0]) as $client
		| {
			google_app_id: $client.client_info.mobilesdk_app_id,
			gcm_defaultSenderId: .project_info.project_number,
			project_id: .project_info.project_id,
			google_api_key: $client.api_key[0].current_key
		}
		| to_entries
		| if all(.[]; .value | type == "string" and test("^[A-Za-z0-9:._-]+$")) then . else error("incomplete") end
		| "<resources>",
			(.[] | "\t<string name=\"\(.key)\" translatable=\"false\">\(.value)</string>"),
			"</resources>"
	' "$TERN_ANDROID_GOOGLE_SERVICES"); then
		echo "build.sh: $TERN_ANDROID_GOOGLE_SERVICES has no Android app $package with an app id, API key, project id and sender id" >&2
		exit 1
	fi
fi

notices=(LICENSE THIRD-PARTY-NOTICES.txt)
for file in "${notices[@]}"; do
	if [[ ! -f $file ]]; then
		echo "build.sh: $file is missing: the APK carries it" >&2
		exit 1
	fi
done

case $target in
aarch64-linux-android) abi=arm64-v8a ;;
x86_64-linux-android) abi=x86_64 ;;
*)
	echo "build.sh: --target is aarch64-linux-android or x86_64-linux-android, not '$target'" >&2
	exit 2
	;;
esac
rustup target add "$target" >/dev/null
# Only this build links the library as a shared object: desktop builds of
# tern keep it an rlib.
cargo rustc -p tern --lib --crate-type cdylib --target "$target" ${flags[@]+"${flags[@]}"} \
	${cargo_args[@]+"${cargo_args[@]}"} -- -C link-arg=-Wl,-z,max-page-size=16384,-z,common-page-size=16384

tools=$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -1)
platform=$(ls -d "$ANDROID_HOME"/platforms/android-* | sort -V | tail -1)
# The live update is built against Android 16's notification API (the calls
# are guarded at run time): an older platform's android.jar lacks it.
level=${platform##*/android-}
if [[ ! -x $tools/aapt2 || ! -f $platform/android.jar || ${level%%[!0-9]*} -lt 36 ]]; then
	echo "build.sh: needs build-tools and Android 16's platform or newer (sdkmanager 'build-tools;35.0.0' 'platforms;android-36')" >&2
	exit 1
fi

out=target/android
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The JVM verifier component must match Cargo's resolved Android shim.
# Keep these pins and checksums in step when that dependency changes.
verifier_version=$(awk '/^name = "rustls-platform-verifier-android"$/ {
	getline; split($0, fields, "\""); print fields[2]; exit
}' Cargo.lock)
if [[ $verifier_version != 0.2.0 ]]; then
	echo "build.sh: update the pinned Android verifier artifacts for Cargo's version $verifier_version" >&2
	exit 1
fi
source tools/android/deps.sh
verifier=rustls-platform-verifier-$verifier_version.aar
fetch "https://raw.githubusercontent.com/rustls/rustls-platform-verifier/maven-archive/android-release-support/maven/org/rustls/rustls-platform-verifier/$verifier_version/$verifier" \
	"$verifier" aa021794230fbc2f0be355999e2cf67398dd563de066a2e17001ffbd0b69101b
dex_deps

# Pushed notifications: Firebase Cloud Messaging 24.1.2, the last release
# before firebase-common kept its state in androidx.datastore (which brings
# kotlinx-serialization, okio and coroutines). Its POM's closure is 53
# artifacts; these are the ones whose classes a registration token and a data
# message can reach from the manifest's PUSH entries and StencilMessagingService
# (found by following calls from them through every jar of the closure). The
# pinned Kotlin runtime above stands for the 1.8.22 they ask for. Left out:
#   - play-services-base, and androidx.fragment with all it needs (activity,
#     loader, viewpager, customview, lifecycle, savedstate, arch.core): nothing
#     kept refers to play-services-base, and only Play services' dialogs and
#     activity-bound API clients, unused here, refer to fragments;
#   - transport-runtime, transport-backend-cct, firebase-encoders-json and
#     javax.inject: firebase-messaging takes its transport as an optional
#     dependency (it exports delivery metrics to BigQuery, off unless a manifest
#     flag turns it on), and it is absent because the manifest does not name
#     firebase-datatransport's registrar. transport-api and
#     firebase-datatransport stay: messaging's own registrar names two of their
#     classes;
#   - kotlinx-coroutines and firebase-common-ktx: only the Kotlin extension
#     registrars load them, and the manifest names none of those;
#   - androidx.legacy with documentfile, localbroadcastmanager and print: for a
#     wakeful receiver of play-services-stats that messaging does not use;
#   - androidx.annotation, error_prone_annotations and org.jetbrains.annotations:
#     read by compilers only (javac warns that it cannot find them).
# Every class is Java 8 bytecode or older: D8 desugars their lambdas and nothing
# else, with no newer D8 than the one pinned above. Bump these together, from
# the new POMs, and merge the AARs' manifests into AndroidManifest.xml's PUSH
# blocks again.
central=https://repo.maven.apache.org/maven2
# Repository, group, artifact, release, packaging, SHA-256.
push_artifacts=(
	"$google com.google.firebase firebase-messaging 24.1.2 aar 8d587f7f3724d5c3c912a95eecf72b01725462317cd3156dd222301956947661"
	"$google com.google.firebase firebase-common 21.0.0 aar 379287d7171371512493681b398e78c341b333cf974ee81a18b1d56e7c2e385d"
	"$google com.google.firebase firebase-components 18.0.0 aar c7c48a3a80f44a499ebd6473bcfc7dd5a45ef523fabe2414a62515ff3c640972"
	"$google com.google.firebase firebase-annotations 16.2.0 jar 46f6d5dfdd2ccf3c40de897a14bd9779314c3319f44bfd31e7e0a20d935a5e3e"
	"$google com.google.firebase firebase-installations 17.2.0 aar de011e6a3b7961de638f172f2cb66ba304eaa989662a9e2b0f48dff774ccc166"
	"$google com.google.firebase firebase-installations-interop 17.1.1 aar fac650680f7921f4ab92f0bb21a09234b12cdaefab2cf70188281d7ea52b8dad"
	"$google com.google.firebase firebase-iid-interop 17.1.0 aar 0b7c3721c84b62e70415307239ed4a7f998989084bf2833f90b9f5bea3095a05"
	"$google com.google.firebase firebase-measurement-connector 19.0.0 aar dba74d6bf94647ee397bf7afb2ab07f6fe8d13157e56785fa540a2a13ed82c99"
	"$google com.google.firebase firebase-datatransport 18.2.0 aar b2b28f6ba173f5e0c4fe3d36a2d7ee5239c7acbf4143b549ecf031a3485b35bb"
	"$google com.google.firebase firebase-encoders 17.0.0 jar 282a5a703f9b7eb56508dde97ea918e95d73318b157050f457f7a86dca750150"
	"$google com.google.firebase firebase-encoders-proto 16.0.0 jar 293db96a0d1d43f033167881b638d8fde844e4e5495f5101cf52295765295e0e"
	"$google com.google.android.datatransport transport-api 3.1.0 aar 7dafc39f0ea835473366acc346f7e67fc8443f4c645d999c3e987bcad6b88c7b"
	"$google com.google.android.gms play-services-cloud-messaging 17.2.0 aar 27255e7fe9706483816b158db25cf319f6a26a0566feff41597ce8807a350e37"
	"$google com.google.android.gms play-services-basement 18.3.0 aar 6c11ae3eb2dd7f17373f919c4c557a70e4cf891bc0c9b66926a0a6445d654352"
	"$google com.google.android.gms play-services-tasks 18.1.0 aar d60575eae39350e6234858bc9d7d775375707ae82a684e6caf7f3e41a12e25a2"
	"$google com.google.android.gms play-services-stats 17.0.2 aar dd4314a53f49a378ec146103d36232b96c75454d29526336ccbdf132941764d3"
	"$google androidx.core core 1.2.0 aar 524b8b88ceb6a74a7e44e6b567a135660f211799904cb218bfee5be1166820b2"
	"$google androidx.versionedparcelable versionedparcelable 1.1.0 aar 9a1d77140ac222b7866b5054ee7d159bc1800987ed2d46dd6afdd145abb710c1"
	"$google androidx.collection collection 1.1.0 jar 632a0e5407461de774409352940e292a291037724207a787820c77daf7d33b72"
	"$google androidx.concurrent concurrent-futures 1.1.0 jar 0ce067c514a0d1049d1bebdf709e344ed3266fe9744275682937cdcb13334e9e"
	"$central com.google.guava listenablefuture 1.0 jar e4ad7607e5c0477c6f890ef26a49cb8d1bb4dffb650bab4502afee64644e3069"
)
# Their classes, for javac and D8; the compiled resources of the AARs that
# have any; and, for aapt2, the package each of those reads its resources as.
push_jars=()
push_res=()
push_packages=()
if [[ -n $push_strings ]]; then
	mkdir "$work/aar"
	for pin in "${push_artifacts[@]}"; do
		read -r repository group artifact release packaging sha <<<"$pin"
		archive=$artifact-$release.$packaging
		fetch "$repository/${group//.//}/$artifact/$release/$archive" "$archive" "$sha"
		if [[ $packaging == jar ]]; then
			push_jars+=("$deps/$archive")
			continue
		fi
		aar=$work/aar/$artifact
		unzip -q "$deps/$archive" -d "$aar"
		push_jars+=("$aar/classes.jar")
		aar_resources=("$aar"/res/*/*)
		if [[ -e ${aar_resources[0]:-} ]]; then
			"$tools/aapt2" compile --dir "$aar/res" -o "$aar/res.zip"
			push_res+=("$aar/res.zip")
			push_packages+=(--extra-packages
				"$(sed -n 's/.*package="\([^"]*\)".*/\1/p' "$aar/AndroidManifest.xml")")
		fi
	done
fi
unzip -q "$deps/$verifier" classes.jar 'res/*' -d "$work/verifier"
# The verifier permits HTTP only for the certificate revocation hosts in
# its network_security_config; the app manifest references this resource.
cp -R "$work/verifier/res" "$work/res"

# Android 9+ uses adaptive vector layers; the launcher owns their mask and size.
# ic_notification is the status bar's icon of the app's notifications.
cp -R app/tern/assets/icon/android/. "$work/res/"
# Notification text is needed even when Firebase starts the process before Rust.
# The resource generator needs Python 3.11+ (tomllib).
python3 tools/android/notification-resources.py "$work/res"
if [[ -n $push_strings ]]; then
	mkdir -p "$work/res/values"
	printf '%s\n' "$push_strings" >"$work/res/values/push.xml"
fi

version=${TERN_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}
IFS=. read -r major minor patch <<<"${version%%[-+]*}"
code=$((major * 10000 + minor * 100 + patch))
# The manifest's PUSH blocks stay only with push; their marker lines never do.
if [[ -n $push_strings ]]; then
	push_blocks=(-e '/^ *<!-- @PUSH_BEGIN@ -->$/d' -e '/^ *<!-- @PUSH_END@ -->$/d')
else
	push_blocks=(-e '/^ *<!-- @PUSH_BEGIN@ -->$/,/^ *<!-- @PUSH_END@ -->$/d')
fi
sed -e "s/@VERSION@/$version/g" -e "s/@VERSION_CODE@/$code/g" "${push_blocks[@]}" \
	tools/android/AndroidManifest.xml >"$work/AndroidManifest.xml"

mkdir "$work/assets"
cp "${notices[@]}" "$work/assets/"

"$tools/aapt2" compile --dir "$work/res" -o "$work/res.zip"
# Platform Java reads the app resources in either variant. With push,
# aapt2 also writes R.java for each AAR package that reads resources there.
mkdir -p "$work/gen"
link=(--java "$work/gen" --custom-package so.stencil.platform)
tools/android/file-media.sh "$work/gen"
java_roots=(lib/platform/src/android/java "$work/gen")
classpath=$work/webkit.jar
if [[ -n $push_strings ]]; then
	link+=("${push_packages[@]}")
	java_roots+=(lib/platform/src/android/java-push)
	classpath+=":$(IFS=:; echo "${push_jars[*]}")"
fi
"$tools/aapt2" link -o "$work/unsigned.apk" -I "$platform/android.jar" \
	--manifest "$work/AndroidManifest.xml" -A "$work/assets" ${debuggable[@]+"${debuggable[@]}"} \
	${link[@]+"${link[@]}"} \
	"$work/res.zip" ${push_res[@]+"${push_res[@]}"}

# Keep NativeActivity's native surface/input queue; this Java subclass supplies
# the real InputConnection for composing text and keyboard clipboard commits,
# and holds the launch screen until the first native frame presented. The
# classes beside it post notifications and hear their buttons, show a host's
# live update, and keep the keys of pushed ones; with push, the messaging
# service that shows those (java-push, the only source that needs Firebase)
# and the R classes join them. The sources are UTF-8, which javac otherwise
# reads in the locale's charset (US-ASCII without one).
mkdir -p "$work/java"
javac -encoding UTF-8 -source 8 -target 8 -bootclasspath "$platform/android.jar:$tools/core-lambda-stubs.jar" \
	-classpath "$classpath" -d "$work/java" \
	$(find "${java_roots[@]}" -name '*.java')
jar cf "$work/stencil-platform.jar" -C "$work/java" .

mkdir -p "$work/apk/lib/$abi"
java -cp "$deps/$r8" com.android.tools.r8.D8 --release --min-api "$ANDROID_API" --lib "$platform/android.jar" \
	--output "$work/apk" "$work/stencil-platform.jar" "$work/webkit.jar" "$work/verifier/classes.jar" "$deps/$kotlin" \
	${push_jars[@]+"${push_jars[@]}"}
"$ANDROID_NDK_TOOLCHAIN/bin/llvm-strip" "$strip" \
	-o "$work/apk/lib/$abi/libtern.so" "${CARGO_TARGET_DIR:-target}/$target/$profile/libtern.so"
# The C++ runtime the C++ dependencies (Luau, SQLite's tooling) link to.
cp "$ANDROID_NDK_TOOLCHAIN/sysroot/usr/lib/$target/libc++_shared.so" "$work/apk/lib/$abi/"
# zipalign cannot fix a misaligned ELF (including a prebuilt library from the NDK).
for lib in "$work"/apk/lib/*/*.so; do
	if ! "$ANDROID_NDK_TOOLCHAIN/bin/llvm-readelf" --elf-output-style=JSON -l "$lib" |
		jq -e '[.[0].ProgramHeaders[].ProgramHeader | select(.Type.Name == "PT_LOAD")] |
			length > 0 and all(.[]; .Alignment >= 16384 and (.Offset % 16384 == .VirtualAddress % 16384))' >/dev/null; then
		echo "build.sh: $lib has invalid 16 KiB ELF load alignment" >&2
		exit 1
	fi
done
(cd "$work/apk" && zip -q -0 "$work/unsigned.apk" lib/*/*.so && zip -q "$work/unsigned.apk" classes*.dex)

if [[ -n ${TERN_ANDROID_KEYSTORE:-} ]]; then
	key=(--ks "$TERN_ANDROID_KEYSTORE" --ks-pass env:TERN_ANDROID_KEYSTORE_PASSWORD
		--key-pass env:TERN_ANDROID_KEYSTORE_PASSWORD)
else
	keystore=$HOME/.android/debug.keystore
	if [[ ! -f $keystore ]]; then
		mkdir -p "$(dirname "$keystore")"
		keytool -genkeypair -keystore "$keystore" -storepass android -keypass android \
			-alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 \
			-dname "CN=Android Debug,O=Android,C=US" >/dev/null
	fi
	key=(--ks "$keystore" --ks-pass pass:android --key-pass pass:android --ks-key-alias androiddebugkey)
fi

mkdir -p "$out"
"$tools/zipalign" -f -P 16 4 "$work/unsigned.apk" "$work/aligned.apk"
"$tools/apksigner" sign "${key[@]}" --out "$out/Tern.apk" "$work/aligned.apk"
"$tools/zipalign" -c -P 16 4 "$out/Tern.apk"
echo "$out/Tern.apk"
