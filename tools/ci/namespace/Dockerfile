# The runner image of the Namespace profiles `tern-linux-large` and
# `tern-linux-xlarge`: what .github/workflows/{ci,tern,tern-sdk}.yml would
# otherwise install in every job. Build caches (target/, Cargo's registry,
# Docker images) live on the profiles' cache volumes, not here.
#
# The pins repeat tools/build/package-tern.sh, rust-toolchain.toml and
# tern.yml: change them together, then push the file to both profiles:
#
#     nsc github profile update --profile_id <id> --dockerfile tools/ci/namespace/Dockerfile
#     nsc github profile rebuild-base-image --profile_id <id>
#
# Wait for both profiles' custom images to be ready before releasing. A
# successful registry push precedes optimization and runner availability.
# The profiles take no build context, so nothing is COPYed in. Both have 32 GB
# of swap (`--swap_memory 32768`): compiling `tern` on a cold cache runs out of
# the large profile's 16 GB.
ARG NAMESPACE_BASE_IMAGE_REF=""
FROM ${NAMESPACE_BASE_IMAGE_REF} AS base

USER root
ENV DEBIAN_FRONTEND=noninteractive

# Cross toolchains (the 20 series for the Windows legs), Ninja, which
# cargo-xwin has CMake generate for, OpenJDK for the Android SDK's tools, mold
# for the Linux gate, and Mesa's software renderers, a font, xkbcommon with its
# keyboard data and jq for its tests.
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential pkg-config git curl ca-certificates xz-utils zip unzip jq \
    python3 openssl gh clang lld llvm cmake ninja-build zlib1g-dev libbz2-dev hfsprogs \
    clang-20 lld-20 llvm-20 openjdk-17-jdk-headless mold \
    mesa-vulkan-drivers libvulkan1 libegl1 libegl-mesa0 libgl1-mesa-dri fonts-dejavu-core \
    libxkbcommon0 xkb-data \
    && rm -rf /var/lib/apt/lists/*

# wasm-pack and binaryen (tern.yml's `web` job), bun, uv, just, cargo-nextest
# and the macOS SDK package-tern.sh pins.
RUN set -eux; cd /tmp; \
    get() { curl -fsSL --retry 5 --retry-all-errors -o "$1" "$2"; echo "$3  $1" | sha256sum -c -; }; \
    get wasm-pack.tgz https://github.com/rustwasm/wasm-pack/releases/download/v0.15.0/wasm-pack-v0.15.0-x86_64-unknown-linux-musl.tar.gz \
        c09f971ecaed9a2efc80fdcea7a00ef6b53c7fadc8c57d1f61b53a6aa66b668a; \
    tar -xzf wasm-pack.tgz -C /usr/local/bin --strip-components=1 --wildcards '*/wasm-pack'; \
    get binaryen.tgz https://github.com/WebAssembly/binaryen/releases/download/version_133/binaryen-version_133-x86_64-linux.tar.gz \
        2dc9c7813f5375db93d96ead4b78222fcc3e2677bbb832297af4797782a37489; \
    tar -xzf binaryen.tgz -C /opt; ln -sf /opt/binaryen-version_133/bin/* /usr/local/bin/; \
    get sdk.tar.xz https://github.com/joseluisq/macosx-sdks/releases/download/15.5/MacOSX15.5.sdk.tar.xz \
        c15cf0f3f17d714d1aa5a642da8e118db53d79429eb015771ba816aa7c6c1cbd; \
    mkdir -p /opt/macos-sdk; tar -xJf sdk.tar.xz -C /opt/macos-sdk; \
    curl -fsSL https://bun.sh/install | BUN_INSTALL=/usr/local bash -s bun-v1.4.5; \
    curl -fsSL https://astral.sh/uv/install.sh | UV_INSTALL_DIR=/usr/local/bin UV_NO_MODIFY_PATH=1 sh; \
    curl -fsSL https://just.systems/install.sh | bash -s -- --to /usr/local/bin; \
    curl -fsSL https://get.nexte.st/latest/linux | tar -xzf - -C /usr/local/bin; \
    rm -rf /tmp/*

# TERN_CROSS_DIR (package-tern.sh's pinned tools and sysroots) is the job
# user's: builds add the musl and arm64 sysroots beside these.
RUN install -d -o runner /opt/tern /opt/tern/cross
USER runner
ENV HOME=/home/runner

# rust-toolchain.toml's toolchain with every target the jobs build, its
# proxies on every job's PATH.
RUN set -eux; \
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain nightly-2026-12-13; \
    "$HOME/.cargo/bin/rustup" component add --toolchain nightly-2026-12-13 rustfmt clippy rust-analyzer rust-src; \
    "$HOME/.cargo/bin/rustup" target add --toolchain nightly-2026-12-13 \
        aarch64-apple-darwin x86_64-apple-darwin aarch64-apple-ios x86_64-pc-windows-msvc aarch64-pc-windows-msvc \
        x86_64-unknown-linux-musl aarch64-unknown-linux-musl aarch64-unknown-linux-gnu \
        aarch64-linux-android x86_64-linux-android wasm32-unknown-unknown; \
    sudo ln -sf "$HOME"/.cargo/bin/* /usr/local/bin/

# cargo-xwin, rcodesign and the Android SDK as package-tern.sh's `tool` and
# Android branch leave them, and cargo-xwin's MSVC CRT and Windows SDK.
RUN set -eux; tmp=$(mktemp -d); cross=/opt/tern/cross; \
    get() { curl -fsSL --retry 5 --retry-all-errors -o "$1" "$2"; echo "$3  $1" | sha256sum -c -; }; \
    get "$tmp/xwin.tgz" https://github.com/rust-cross/cargo-xwin/releases/download/v0.23.1/cargo-xwin-v0.23.1.x86_64-unknown-linux-musl.tar.gz \
        c492c6dfb7e5ac0eee586b796e0fc950ba13077e7f0bbb046f445d71790d5360; \
    mkdir "$cross/cargo-xwin-0.23.1"; tar -xzf "$tmp/xwin.tgz" -C "$cross/cargo-xwin-0.23.1"; \
    get "$tmp/rcodesign.tgz" https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign%2F0.29.0/apple-codesign-0.29.0-x86_64-unknown-linux-musl.tar.gz \
        dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002; \
    mkdir "$cross/rcodesign-0.29.0"; tar -xzf "$tmp/rcodesign.tgz" -C "$cross/rcodesign-0.29.0" --strip-components=1; \
    cd "$tmp"; cargo new -q --vcs none probe; cd probe; \
    for target in x86_64-pc-windows-msvc aarch64-pc-windows-msvc; do \
        "$cross/cargo-xwin-0.23.1/cargo-xwin" xwin env --target "$target" >/dev/null; \
    done; \
    get "$tmp/cmdline.zip" https://dl.google.com/android/repository/commandlinetools-linux-16111833_latest.zip \
        0877a1d048fe4a24efe2eff536ca4223f7adeb58648bb81909d33c446918cfa8; \
    unzip -q "$tmp/cmdline.zip" -d "$tmp"; \
    sdk=$cross/android-sdk; mkdir -p "$sdk/cmdline-tools"; mv "$tmp/cmdline-tools" "$sdk/cmdline-tools/latest"; \
    JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64 "$sdk/cmdline-tools/latest/bin/sdkmanager" --sdk_root="$sdk" \
        --install 'platforms;android-36' 'build-tools;35.0.0' 'ndk;27.1.12297006' </dev/null; \
    test -f "$sdk/platforms/android-36/android.jar"; test -x "$sdk/build-tools/35.0.0/aapt2"; \
    test -d "$sdk/ndk/27.1.12297006"; \
    test -x "$(llvm-config --bindir)/ld64.lld"; \
    just --version; bun --version; cargo-nextest --version; \
    echo 'platforms;android-36 build-tools;35.0.0 ndk;27.1.12297006' >"$sdk/.installed"; \
    rm -rf "$tmp"
