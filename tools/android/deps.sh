# Sourced by the APK build and Android Java tests, with a private $work directory.
deps=target/android/deps
mkdir -p "$deps"
fetch() {
	local url=$1 name=$2 expected=$3 file actual
	file=$deps/$name
	if [[ ! -f $file ]]; then
		file=$work/$name
		curl -fsSL --retry 3 -o "$file" "$url"
	fi
	actual=$(shasum -a 256 "$file")
	if [[ ${actual%% *} != "$expected" ]]; then
		echo "$file has SHA-256 ${actual%% *}, not $expected" >&2
		exit 1
	fi
	if [[ $file == "$work/$name" ]]; then
		mv "$file" "$deps/$name"
	fi
}

# WebViewCompat.setProfile isolates embedded pages from browser sign-ins.
google=https://dl.google.com/dl/android/maven2
webkit=webkit-1.18.0.aar
fetch "$google/androidx/webkit/webkit/1.18.0/$webkit" "$webkit" \
	f15a0bd7d51f4bb8dffdd3a2cf5829f9a7de9ad4ba2682fa85d619032050581f
unzip -p "$deps/$webkit" classes.jar >"$work/webkit.jar"

# Runtime and dexer shared by the APK and the on-device profile test.
dex_deps() {
	kotlin=kotlin-stdlib-2.2.10.jar
	fetch "https://repo.maven.apache.org/maven2/org/jetbrains/kotlin/kotlin-stdlib/2.2.10/$kotlin" \
		"$kotlin" 9c67cc79efd6b9215b49d2a4308f5f3433537376c7c88e89bdd6729bd096e61a
	# Kotlin 2.2 needs D8/R8 8.10.21 or newer; SDK build-tools 35 ships 8.6.
	r8=r8-8.10.21.jar
	fetch "$google/com/android/tools/r8/8.10.21/$r8" \
		"$r8" bbdf3f6431af895d72a5f4bed6fbdde2b43241ec98b36992c554ce4a6dd7892b
}
