#!/usr/bin/env bash
# Builds Tern for iOS and assembles target/ios/<sim|device>/Tern.app, with
# its Notification Service Extension in PlugIns/TernNotify.appex, its
# Live Activity's WidgetKit extension in PlugIns/TernActivity.appex and its
# Share Extension in PlugIns/TernShare.appex.
#
#   tools/ios/build.sh [sim|device] [--release | --profile NAME] [--objects DIR | -- CARGO_ARGS...]
#
# sim: aarch64-apple-ios-sim, ad-hoc signed, the extensions first. As Xcode
# does for the simulator, each executable's entitlements
# (tools/ios/Tern.entitlements: the application identifier the simulator's
# Keychain needs, the app group the app shares with its extensions, and
# `aps-environment`; tools/ios/extensions/notify/TernNotify.entitlements;
# tools/ios/extensions/activity/TernActivity.entitlements;
# tools/ios/extensions/share/TernShare.entitlements) are linked into
# its `__TEXT,__entitlements` section rather than into the signature, which
# the simulator refuses for an ad-hoc identity.
# device: aarch64-apple-ios, signed when TERN_IOS_IDENTITY (a codesigning
# identity) and TERN_IOS_PROFILE (a .mobileprovision for so.stencil.tern or the
# team's wildcard) are set; otherwise left unsigned. Each bundle is signed
# with the entitlements of its own profile, so the extension is built only
# when TERN_IOS_PROFILE_NOTIFY names a .mobileprovision for
# so.stencil.tern.TernNotify; without it the app ships alone (build.sh says
# so) and pushed notifications show the gateway's fallback text. Likewise
# TERN_IOS_PROFILE_ACTIVITY, a .mobileprovision for
# so.stencil.tern.TernActivity: without it the Live Activity has nothing to
# draw it and does not show. And TERN_IOS_PROFILE_SHARE, a .mobileprovision
# for so.stencil.tern.TernShare: without it Tern is not in the share sheet.
# Push needs more than the team's wildcard
# grants: the app's profile must carry Push Notifications
# (`aps-environment`) and every profile the app group group.so.stencil.tern;
# tools/ios/dev-profiles.sh (`just tern-ios-profiles`) makes development
# profiles that do.
# An Apple Distribution identity and App Store Connect profiles sign it for
# TestFlight (tools/ios/testflight.sh).
# The Live Activity's Swift (tools/ios/extensions) reaches the Rust
# executable as a static library, libTernActivityBridge.a, which this script
# compiles with swiftc and hands to the link through the target's RUSTFLAGS
# together with what a Swift library needs from it; no build script knows of
# it, so cargo builds and checks the iOS targets without Swift. The buttons
# of the activity need Metadata.appintents in the app, which
# appintentsmetadataprocessor makes from the bridge.
# Cargo builds the dev profile, --release's or the one named (TestFlight
# builds `ci`), handing it CARGO_ARGS. With --objects cargo builds nothing:
# DIR is the unpacked link of a device build compiled on Linux
# (tools/ios/compile.sh), done here with what this script adds to it.
# Profiles but dev ship the app's and
# the extensions' executables without their symbol tables or dyld export
# tries, as macOS packages do (tools/build/package-tern.sh); the app's
# unstripped one stays at target/<target>/<profile>/tern, which `atos -o`
# symbolicates crash reports against.
# The app's version is $TERN_VERSION (the release), else the workspace's, as
# MAJOR.MINOR.PATCH: App Store Connect takes no pre-release. Its build number
# is $TERN_IOS_BUILD_NUMBER, else that MAJOR.MINOR.PATCH. Info.plist records
# the SDK and Xcode as Xcode's builds do (App Store Connect refuses a build
# without), and the bundle carries tools/ios/PrivacyInfo.xcprivacy, LICENSE
# and THIRD-PARTY-NOTICES.txt (the build fails without them). The extensions
# have the app's version and build
# number, the notification extension its own privacy manifest.
set -euo pipefail
cd "$(dirname "$0")/../.."
source tools/ios/env.sh

kind=${1:-sim}
shift || true
# $profile is Cargo's output directory: dev builds into debug.
profile=debug
flags=()
cargo_args=()
objects=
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
	--objects)
		if [[ ! -f ${2:-}/args ]]; then
			echo "build.sh: --objects needs a directory tools/ios/compile.sh packed" >&2
			exit 2
		fi
		objects=$(cd "$2" && pwd)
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
case $kind in
sim) target=aarch64-apple-ios-sim platform=iPhoneSimulator sdk=iphonesimulator ;;
device) target=aarch64-apple-ios platform=iPhoneOS sdk=iphoneos ;;
*) echo "build.sh: expected sim or device, got $kind" >&2; exit 2 ;;
esac
if [[ -n $objects && $kind != device ]]; then
	echo "build.sh: --objects links for a device" >&2
	exit 2
fi

for tool in swiftc appintentsmetadataprocessor; do
	xcrun --sdk "$sdk" --find "$tool" >/dev/null 2>&1 || {
		echo "build.sh: Xcode's $tool is missing for the $sdk SDK (the Live Activity's bridge and" \
			"extensions are built with it): install Xcode, or name one in DEVELOPER_DIR" >&2
		exit 1
	}
done

export IPHONEOS_DEPLOYMENT_TARGET=$ios_target
sdk_path=$(xcrun --sdk "$sdk" --show-sdk-path)
toolchain=$(dirname "$(dirname "$(dirname "$(xcrun --sdk "$sdk" --find swiftc)")")")
extensions=$PWD/tools/ios/extensions
simulator=
[[ $kind == sim ]] && simulator=-simulator

# libTernActivityBridge.a (tools/ios/extensions/bridge): the C functions
# lib/platform calls for the Live Activity, the App Intents of its
# buttons, and the opener of a content state's sealed text, without which
# it shows no state. It is compiled for the app's deployment target and guards
# ActivityKit with @available, which leaves that framework weak-linked. -wmo
# makes it one object file. The const values, gathered for the protocols
# Xcode gathers them for (bridge/appintents-protocols.json), are what the
# App Intents metadata is made from below.
bridge=$PWD/target/ios/$kind/bridge
bridge_sources=(
	"$extensions/shared/ActivityState.swift"
	"$extensions/shared/ActivityAttributes.swift"
	"$extensions/shared/ActivityText.swift"
	"$extensions/shared/AnswerIntent.swift"
	"$extensions/shared/KeyStore.swift"
	"$extensions/shared/Sealed.swift"
	"$extensions/bridge/ActivityBridge.swift"
)
mkdir -p "$bridge"
# The library is compiled again when its sources, compiler or SDK changed.
# Cargo does not watch what a link argument names: a profile whose executable
# was linked with another library (or whose link left no dependency info)
# loses the products of Tern's own package, so cargo builds that package and
# links once more.
stamp=$({
	xcrun --sdk "$sdk" swiftc --version 2>&1
	xcrun --sdk "$sdk" --show-sdk-build-version
	echo "$target $IPHONEOS_DEPLOYMENT_TARGET"
	cat "${bridge_sources[@]}" "$extensions/bridge/appintents-protocols.json"
} | shasum -a 256)
if [[ ! -f $bridge/libTernActivityBridge.a || $(cat "$bridge/stamp" 2>/dev/null) != "$stamp" ]]; then
	xcrun --sdk "$sdk" swiftc -target "arm64-apple-ios$IPHONEOS_DEPLOYMENT_TARGET$simulator" -sdk "$sdk_path" \
		-parse-as-library -emit-library -static -wmo -O -module-name TernActivityBridge \
		-emit-const-values-path "$bridge/TernActivityBridge.swiftconstvalues" \
		-Xfrontend -const-gather-protocols-file -Xfrontend "$extensions/bridge/appintents-protocols.json" \
		-o "$bridge/libTernActivityBridge.a" "${bridge_sources[@]}"
	echo "$stamp" >"$bridge/stamp"
fi
if [[ -z $objects && (! -f $bridge/$profile.dependency_info || $(cat "$bridge/linked-$profile" 2>/dev/null) != "$stamp") ]]; then
	rm -f "$bridge/linked-$profile"
	cargo clean -p tern --target "$target" ${flags[@]+"${flags[@]}"}
fi

# What the link of the Rust executable takes besides Rust's own: the bridge,
# loaded whole so the intent types are in the executable whatever calls it;
# where a Swift library's own libraries are (the compatibility archives in
# the toolchain, libswift*.tbd in the SDK; the frameworks and libraries
# themselves are named in the bridge's object file) and the run path Swift
# links with; the linker's dependency info, which the App Intents metadata
# step reads; and for the simulator the entitlements section.
# Swift's `#available` checks in the bridge call ___isPlatformVersionAtLeast,
# which is in clang's runtime archive. clang's driver links that archive by
# itself, but rustc asks for no default libraries, and a release profile's
# link has no other definition of the symbol.
clang_rt=$(xcrun --sdk "$sdk" clang -print-resource-dir)/lib/darwin/libclang_rt.ios
[[ $kind == sim ]] && clang_rt+=sim
clang_rt+=.a
link_args=(
	"-Wl,-force_load,$bridge/libTernActivityBridge.a"
	"-L$toolchain/usr/lib/swift/$sdk"
	"-L$sdk_path/usr/lib/swift"
	"-Wl,-rpath,/usr/lib/swift"
	"-Wl,-dependency_info,$bridge/$profile.dependency_info"
	"$clang_rt"
)
if [[ $kind == sim ]]; then
	link_args+=("-Wl,-sectcreate,__TEXT,__entitlements,$PWD/tools/ios/Tern.entitlements")
fi
if [[ -n $objects ]]; then
	exe=target/$target/$profile/tern
	link=()
	while IFS= read -r arg; do
		link+=("${arg//@LINK@/$objects}")
	done <"$objects/args"
	mkdir -p "${exe%/*}"
	rm -rf "$exe" "$exe.dSYM"
	xcrun --sdk "$sdk" clang "${link[@]}" "${link_args[@]}" -o "$exe"
	# While the objects are there: the executable's debug map names them.
	xcrun dsymutil "$exe"
	# Cargo's next build here links its own.
	rm -f "$bridge/linked-$profile"
else
	rustflags=
	for arg in "${link_args[@]}"; do
		if [[ $arg == *[[:space:]]* ]]; then
			echo "build.sh: a space in a path cannot be passed to the linker through RUSTFLAGS: $arg" >&2
			exit 1
		fi
		rustflags+="${rustflags:+ }-Clink-arg=$arg"
	done
	if [[ $kind == sim ]]; then
		export CARGO_TARGET_AARCH64_APPLE_IOS_SIM_RUSTFLAGS=$rustflags
	else
		export CARGO_TARGET_AARCH64_APPLE_IOS_RUSTFLAGS=$rustflags
	fi
	# Without exports (app/tern/build.rs), strip can drop the weak C++
	# definitions (Luau's) dyld would otherwise need to coalesce.
	if [[ $profile != debug ]]; then
		export TERN_NO_EXPORTS=1
	fi
	rustup target add "$target" >/dev/null
	cargo build -p tern --bin tern --target "$target" ${flags[@]+"${flags[@]}"} \
		${cargo_args[@]+"${cargo_args[@]}"}
	echo "$stamp" >"$bridge/linked-$profile"
fi

app="target/ios/$kind/Tern.app"
rm -rf "$app"
mkdir -p "$app"
if [[ $profile != debug ]]; then
	xcrun strip -o "$app/Tern" "target/$target/$profile/tern"
else
	cp "target/$target/$profile/tern" "$app/Tern"
fi
version=${TERN_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}
version=${version%%[-+]*}
# The SDK and Xcode, as Xcode records them: `xcodebuild -version` prints
# `Xcode 27.0.1` and `Build version 27A…`, DTXcode is 2701.
sdk_version=$(xcrun --sdk "$sdk" --show-sdk-version)
sdk_build=$(xcrun --sdk "$sdk" --show-sdk-build-version)
xcode=$(xcodebuild -version)
IFS=. read -r xcode_major xcode_minor xcode_patch <<<"$(sed -n 's/^Xcode //p' <<<"$xcode")"
# Writes a bundle's Info.plist from its template: the version, build number
# and platform filled in, the SDK and Xcode added.
info_plist() { # <template> <bundle>
	sed -e "s/@VERSION@/$version/g" -e "s/@BUILD@/${TERN_IOS_BUILD_NUMBER:-$version}/g" \
		-e "s/@PLATFORM@/$platform/g" "$1" >"$2/Info.plist"
	/usr/libexec/PlistBuddy \
		-c "Add :BuildMachineOSBuild string $(sw_vers -buildVersion)" \
		-c 'Add :DTCompiler string com.apple.compilers.llvm.clang.1_0' \
		-c "Add :DTPlatformBuild string $sdk_build" \
		-c "Add :DTPlatformName string $sdk" \
		-c "Add :DTPlatformVersion string $sdk_version" \
		-c "Add :DTSDKBuild string $sdk_build" \
		-c "Add :DTSDKName string $sdk$sdk_version" \
		-c "Add :DTXcode string $(printf '%02d%d%d' "$xcode_major" "${xcode_minor:-0}" "${xcode_patch:-0}")" \
		-c "Add :DTXcodeBuild string $(sed -n 's/^Build version //p' <<<"$xcode")" \
		"$2/Info.plist" >/dev/null
}
info_plist tools/ios/Info.plist "$app"
cp tools/ios/PrivacyInfo.xcprivacy "$app/"
for file in LICENSE THIRD-PARTY-NOTICES.txt; do
	if [[ ! -f $file ]]; then
		echo "build.sh: $file is missing: the app carries it" >&2
		exit 1
	fi
	cp "$file" "$app/"
done

# The app icon (app/tern/assets/icon/ios, `just tern-icons`): an asset
# catalog compiled into Assets.car, whose Info.plist keys (CFBundleIcons,
# CFBundleIconName) actool reports in a partial plist merged into the app's.
# Without actool, the 60 pt iPhone and 76/83.5 pt iPad renders as loose
# files that CFBundleIconFiles names.
icon=app/tern/assets/icon/ios/AppIcon-1024.png
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
alt_icons_dir=app/tern/assets/icon/variants/ios
if xcrun --sdk "$sdk" --find actool >/dev/null 2>&1; then
	set_dir="$work/Assets.xcassets/AppIcon.appiconset"
	mkdir -p "$set_dir"
	printf '{"info":{"author":"xcode","version":1}}\n' >"$work/Assets.xcassets/Contents.json"
	cat >"$set_dir/Contents.json" <<-'EOF'
	{
	  "images" : [
	    { "filename" : "AppIcon-1024.png", "idiom" : "universal", "platform" : "ios", "size" : "1024x1024" }
	  ],
	  "info" : { "author" : "xcode", "version" : 1 }
	}
	EOF
	cp "$icon" "$set_dir/AppIcon-1024.png"
	alt_flags=()
	if [[ -d $alt_icons_dir ]]; then
		for alt_png in "$alt_icons_dir"/*-1024.png; do
			[[ -f $alt_png ]] || continue
			alt_name=$(basename "$alt_png" -1024.png)
			alt_set="$work/Assets.xcassets/${alt_name}.appiconset"
			mkdir -p "$alt_set"
			cat >"$alt_set/Contents.json" <<-EOF
			{
			  "images" : [
			    { "filename" : "${alt_name}-1024.png", "idiom" : "universal", "platform" : "ios", "size" : "1024x1024" }
			  ],
			  "info" : { "author" : "xcode", "version" : 1 }
			}
			EOF
			cp "$alt_png" "$alt_set/${alt_name}-1024.png"
			alt_flags+=(--alternate-app-icon "$alt_name")
		done
	fi
	xcrun --sdk "$sdk" actool --compile "$app" --platform "$sdk" \
		--minimum-deployment-target "$IPHONEOS_DEPLOYMENT_TARGET" --target-device iphone --target-device ipad \
		--app-icon AppIcon ${alt_flags[@]+"${alt_flags[@]}"} --output-partial-info-plist "$work/partial.plist" \
		--errors --warnings --notices --output-format human-readable-text \
		"$work/Assets.xcassets" >"$work/actool.log" || { cat "$work/actool.log" >&2; exit 1; }
	/usr/libexec/PlistBuddy -c "Merge $work/partial.plist" "$app/Info.plist" >/dev/null
else
	sips -z 120 120 "$icon" --out "$app/AppIcon60x60@2x.png" >/dev/null
	sips -z 180 180 "$icon" --out "$app/AppIcon60x60@3x.png" >/dev/null
	sips -z 152 152 "$icon" --out "$app/AppIcon76x76@2x~ipad.png" >/dev/null
	sips -z 167 167 "$icon" --out "$app/AppIcon83.5x83.5@2x~ipad.png" >/dev/null
	/usr/libexec/PlistBuddy \
		-c 'Add :CFBundleIcons:CFBundlePrimaryIcon:CFBundleIconFiles array' \
		-c 'Add :CFBundleIcons:CFBundlePrimaryIcon:CFBundleIconFiles:0 string AppIcon60x60' \
		-c 'Add :CFBundleIcons~ipad:CFBundlePrimaryIcon:CFBundleIconFiles array' \
		-c 'Add :CFBundleIcons~ipad:CFBundlePrimaryIcon:CFBundleIconFiles:0 string AppIcon60x60' \
		-c 'Add :CFBundleIcons~ipad:CFBundlePrimaryIcon:CFBundleIconFiles:1 string AppIcon76x76' \
		-c 'Add :CFBundleIcons~ipad:CFBundlePrimaryIcon:CFBundleIconFiles:2 string AppIcon83.5x83.5' \
		"$app/Info.plist" >/dev/null
	if [[ -d $alt_icons_dir ]]; then
		for alt_png in "$alt_icons_dir"/*-1024.png; do
			[[ -f $alt_png ]] || continue
			alt_name=$(basename "$alt_png" -1024.png)
			sips -z 120 120 "$alt_png" --out "$app/${alt_name}60x60@2x.png" >/dev/null
			sips -z 180 180 "$alt_png" --out "$app/${alt_name}60x60@3x.png" >/dev/null
			sips -z 152 152 "$alt_png" --out "$app/${alt_name}76x76@2x~ipad.png" >/dev/null
			sips -z 167 167 "$alt_png" --out "$app/${alt_name}83.5x83.5@2x~ipad.png" >/dev/null
			/usr/libexec/PlistBuddy \
				-c "Add :CFBundleIcons:CFBundleAlternateIcons:${alt_name}:CFBundleIconFiles array" \
				-c "Add :CFBundleIcons:CFBundleAlternateIcons:${alt_name}:CFBundleIconFiles:0 string ${alt_name}60x60" \
				-c "Add :CFBundleIcons~ipad:CFBundleAlternateIcons:${alt_name}:CFBundleIconFiles array" \
				-c "Add :CFBundleIcons~ipad:CFBundleAlternateIcons:${alt_name}:CFBundleIconFiles:0 string ${alt_name}60x60" \
				-c "Add :CFBundleIcons~ipad:CFBundleAlternateIcons:${alt_name}:CFBundleIconFiles:1 string ${alt_name}76x76" \
				-c "Add :CFBundleIcons~ipad:CFBundleAlternateIcons:${alt_name}:CFBundleIconFiles:2 string ${alt_name}83.5x83.5" \
				"$app/Info.plist" >/dev/null
		done
	fi
fi
plutil -lint "$app/Info.plist" >/dev/null

# Metadata.appintents, without which the Live Activity's buttons do nothing.
# With it in the app (and not in the extension that draws them) the system
# performs their intents in the app's process. The sources are named by the
# very paths swiftc was given, and the executable is the one cargo linked,
# before any stripping.
printf '%s\n' "${bridge_sources[@]}" >"$work/TernActivityBridge.SwiftFileList"
echo "$bridge/TernActivityBridge.swiftconstvalues" >"$work/TernActivityBridge.SwiftConstValuesFileList"
: >"$work/TernActivityBridge.DependencyMetadataFileList"
: >"$work/TernActivityBridge.DependencyStaticMetadataFileList"
xcrun --sdk "$sdk" appintentsmetadataprocessor \
	--toolchain-dir "$toolchain" \
	--module-name TernActivityBridge \
	--sdk-root "$sdk_path" \
	--xcode-version "$(sed -n 's/^Build version //p' <<<"$xcode")" \
	--platform-family iOS \
	--deployment-target "$IPHONEOS_DEPLOYMENT_TARGET" \
	--bundle-identifier "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Info.plist")" \
	--output "$PWD/$app" \
	--target-triple "arm64-apple-ios$IPHONEOS_DEPLOYMENT_TARGET$simulator" \
	--binary-file "$PWD/target/$target/$profile/tern" \
	--dependency-file "$bridge/$profile.dependency_info" \
	--stringsdata-file "$work/TernActivityBridge.stringsdata" \
	--source-file-list "$work/TernActivityBridge.SwiftFileList" \
	--metadata-file-list "$work/TernActivityBridge.DependencyMetadataFileList" \
	--static-metadata-file-list "$work/TernActivityBridge.DependencyStaticMetadataFileList" \
	--swift-const-vals-list "$work/TernActivityBridge.SwiftConstValuesFileList" \
	--compile-time-extraction --deployment-aware-processing --validate-assistant-intents \
	--no-app-shortcuts-localization >"$work/appintents.log" 2>&1 || { cat "$work/appintents.log" >&2; exit 1; }
if [[ ! -f $app/Metadata.appintents/extract.actionsdata ]]; then
	cat "$work/appintents.log" >&2
	echo "build.sh: appintentsmetadataprocessor made no Metadata.appintents: the Live Activity's" \
		"buttons would do nothing" >&2
	exit 1
fi

# TernNotify.appex, the Notification Service Extension that opens the sealed
# text of pushed notifications (tools/ios/extensions; `test-extensions.sh`
# tests its Swift on the Mac). swiftc compiles and links it; an extension's
# entry point is Foundation's NSExtensionMain, not a `main` of its own.
notify="$app/PlugIns/TernNotify.appex"
if [[ $kind == sim || -n ${TERN_IOS_PROFILE_NOTIFY:-} ]]; then
	triple=arm64-apple-ios$IPHONEOS_DEPLOYMENT_TARGET
	swift_flags=()
	if [[ $kind == sim ]]; then
		triple+=-simulator
		swift_flags=(-Xlinker -sectcreate -Xlinker __TEXT -Xlinker __entitlements
			-Xlinker "$PWD/tools/ios/extensions/notify/TernNotify.entitlements")
	fi
	xcrun --sdk "$sdk" swiftc -target "$triple" -sdk "$(xcrun --sdk "$sdk" --show-sdk-path)" \
		-parse-as-library -application-extension -wmo -O -module-name TernNotify \
		-Xlinker -e -Xlinker _NSExtensionMain ${swift_flags[@]+"${swift_flags[@]}"} \
		-o "$work/TernNotify" \
		"$PWD/tools/ios/extensions/shared/KeyStore.swift" \
		"$PWD/tools/ios/extensions/shared/Sealed.swift" \
		"$PWD/tools/ios/extensions/shared/SeqLedger.swift" \
		"$PWD/tools/ios/extensions/notify/NotificationService.swift"
	mkdir -p "$notify"
	if [[ $profile != debug ]]; then
		xcrun strip -o "$notify/TernNotify" "$work/TernNotify"
	else
		cp "$work/TernNotify" "$notify/TernNotify"
	fi
	info_plist tools/ios/extensions/notify/Info.plist "$notify"
	plutil -lint "$notify/Info.plist" >/dev/null
	cp tools/ios/extensions/notify/PrivacyInfo.xcprivacy "$notify/"
else
	echo "build.sh: TernNotify.appex is left out (set TERN_IOS_PROFILE_NOTIFY to embed it):" \
		"pushed notifications will show the gateway's fallback text" >&2
fi

# TernActivity.appex, the WidgetKit extension that draws the Live Activity
# on the Lock Screen and in the Dynamic Island (tools/ios/extensions/activity;
# its preview, tools/ios/extensions/preview, shoots it on a simulator). It
# exists from iOS 17.2, where the activity's API does.
activity="$app/PlugIns/TernActivity.appex"
if [[ $kind == sim || -n ${TERN_IOS_PROFILE_ACTIVITY:-} ]]; then
	swift_flags=()
	if [[ $kind == sim ]]; then
		swift_flags=(-Xlinker -sectcreate -Xlinker __TEXT -Xlinker __entitlements
			-Xlinker "$extensions/activity/TernActivity.entitlements")
	fi
	xcrun --sdk "$sdk" swiftc -target "arm64-apple-ios17.2$simulator" -sdk "$sdk_path" \
		-parse-as-library -application-extension -wmo -O -module-name TernActivity \
		-Xlinker -e -Xlinker _NSExtensionMain ${swift_flags[@]+"${swift_flags[@]}"} \
		-o "$work/TernActivity" \
		"$extensions/shared/ActivityState.swift" \
		"$extensions/shared/ActivityAttributes.swift" \
		"$extensions/shared/ActivityText.swift" \
		"$extensions/shared/AnswerIntent.swift" \
		"$extensions/shared/KeyStore.swift" \
		"$extensions/shared/Sealed.swift" \
		"$extensions"/activity/*.swift
	mkdir -p "$activity"
	if [[ $profile != debug ]]; then
		xcrun strip -o "$activity/TernActivity" "$work/TernActivity"
	else
		cp "$work/TernActivity" "$activity/TernActivity"
	fi
	info_plist tools/ios/extensions/activity/Info.plist "$activity"
	plutil -lint "$activity/Info.plist" >/dev/null
else
	echo "build.sh: TernActivity.appex is left out (set TERN_IOS_PROFILE_ACTIVITY to embed it):" \
		"the Live Activity will not show" >&2
fi

# TernShare.appex, the Share Extension that takes images shared to Tern into
# the app group's inbox, which the app drains (tools/ios/extensions/share;
# `test-extensions.sh` tests the inbox's Swift on the Mac).
share="$app/PlugIns/TernShare.appex"
if [[ $kind == sim || -n ${TERN_IOS_PROFILE_SHARE:-} ]]; then
	swift_flags=()
	if [[ $kind == sim ]]; then
		swift_flags=(-Xlinker -sectcreate -Xlinker __TEXT -Xlinker __entitlements
			-Xlinker "$extensions/share/TernShare.entitlements")
	fi
	xcrun --sdk "$sdk" swiftc -target "arm64-apple-ios$IPHONEOS_DEPLOYMENT_TARGET$simulator" -sdk "$sdk_path" \
		-parse-as-library -application-extension -wmo -O -module-name TernShare \
		-Xlinker -e -Xlinker _NSExtensionMain ${swift_flags[@]+"${swift_flags[@]}"} \
		-o "$work/TernShare" \
		"$extensions/shared/Inbox.swift" \
		"$extensions/share/ShareViewController.swift"
	mkdir -p "$share"
	if [[ $profile != debug ]]; then
		xcrun strip -o "$share/TernShare" "$work/TernShare"
	else
		cp "$work/TernShare" "$share/TernShare"
	fi
	info_plist tools/ios/extensions/share/Info.plist "$share"
	plutil -lint "$share/Info.plist" >/dev/null
else
	echo "build.sh: TernShare.appex is left out (set TERN_IOS_PROFILE_SHARE to embed it):" \
		"Tern will not be in the share sheet" >&2
fi

# Signs a bundle for a device with the entitlements its provisioning profile
# grants, and embeds the profile.
sign_device() { # <bundle> <profile>
	cp "$2" "$1/embedded.mobileprovision"
	security cms -D -i "$2" >"$work/profile.plist"
	plutil -extract Entitlements xml1 -o "$work/entitlements.plist" "$work/profile.plist"
	# A wildcard profile (TEAM.*, Xcode's team profile) grants TEAM.<bundle id>:
	# as Xcode does, the signature names the bundle's own identifier.
	local bundle
	bundle=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$1/Info.plist")
	sed -i '' "s|\.\*</string>|.$bundle</string>|" "$work/entitlements.plist"
	codesign --force --sign "$TERN_IOS_IDENTITY" --entitlements "$work/entitlements.plist" "$1"
}

# Inside out: the app's signature seals the signed extensions and the App
# Intents metadata.
if [[ $kind == sim ]]; then
	codesign --force --sign - --timestamp=none "$notify"
	codesign --force --sign - --timestamp=none "$activity"
	codesign --force --sign - --timestamp=none "$share"
	codesign --force --sign - --timestamp=none "$app"
elif [[ -n ${TERN_IOS_IDENTITY:-} && -n ${TERN_IOS_PROFILE:-} ]]; then
	if [[ -d $notify ]]; then
		sign_device "$notify" "$TERN_IOS_PROFILE_NOTIFY"
	fi
	if [[ -d $activity ]]; then
		sign_device "$activity" "$TERN_IOS_PROFILE_ACTIVITY"
	fi
	if [[ -d $share ]]; then
		sign_device "$share" "$TERN_IOS_PROFILE_SHARE"
	fi
	sign_device "$app" "$TERN_IOS_PROFILE"
else
	echo "build.sh: $app is unsigned (set TERN_IOS_IDENTITY and TERN_IOS_PROFILE to sign it)" >&2
fi
echo "$app"
