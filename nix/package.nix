{
  lib,
  stdenv,
  stdenvAdapters,
  rustPlatform,
  cmake,
  pkg-config,
  oniguruma,
  sqlite,
  zstd,
  versionCheckHook,
  addDriverRunpath ? null,
  wayland ? null,
  libxkbcommon ? null,
  libxcb ? null,
  libx11 ? null,
  vulkan-loader ? null,
  libglvnd ? null,
  libpulseaudio ? null,
  pipewire ? null,
  linux-pam ? null,
  webkitgtk_4_1 ? null,
  apple-sdk_15 ? null,
  withWebkit ? true,
}:
let
  inherit (lib.lists)
    findFirst
    head
    map
    optional
    optionals
    ;
  inherit (lib.strings)
    makeLibraryPath
    match
    optionalString
    readFile
    splitString
    ;
  inherit (lib.trivial) importTOML;
  inherit (stdenv.hostPlatform) isDarwin isLinux;

  changelogVersion = findFirst (matched: matched != null) null (
    map (match "## ([0-9]+\\.[0-9]+\\.[0-9]+[^[:space:]]*)") (
      splitString "\n" (readFile ../app/tern/CHANGELOG.md)
    )
  );
  version =
    if changelogVersion != null then
      head changelogVersion
    else
      (importTOML ../Cargo.toml).workspace.package.version;

  buildRustPackage = rustPlatform.buildRustPackage.override {
    stdenv = if isLinux then stdenvAdapters.useMoldLinker stdenv else stdenv;
  };

  linuxRuntimeLibs = [
    wayland
    libxkbcommon
    libxcb
    libx11
    vulkan-loader
    libglvnd
    libpulseaudio
    pipewire
    linux-pam
  ]
  ++ optional withWebkit webkitgtk_4_1;
in
buildRustPackage (finalAttrs: {
  pname = "tern";
  inherit version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../.cargo/config.toml
      ../Cargo.toml
      ../Cargo.lock
      ../LICENSE
      ../THIRD-PARTY-NOTICES.txt
      ../app
      ../docs/src
      ../lib
      ../sdk
      ../vendor
    ];
  };

  cargoLock = {
    lockFile = ../Cargo.lock;
    # Git dependencies are pinned by their commit in the lock file, so a bump
    # needs no hash here.
    allowBuiltinFetchGit = true;
  };

  nativeBuildInputs = [
    cmake
    pkg-config
  ]
  ++ optional isLinux addDriverRunpath;

  buildInputs = [
    oniguruma
    sqlite
    zstd
  ]
  ++ optional isDarwin apple-sdk_15;

  # CMake is only invoked by Cargo build scripts.
  dontUseCmakeConfigure = true;

  # Match tools/build/package-tern.sh release features and macOS tray helper.
  cargoBuildFlags = [
    "--locked"
    "--package"
    "tern"
    "--bin"
    "tern"
  ]
  ++ optionals isDarwin [
    "--package"
    "tern-tray"
    "--bin"
    "tern-tray"
  ];

  # The shipping profile: `tern web serve` then loads the release's web client.
  buildType = "ci";
  buildNoDefaultFeatures = true;
  buildFeatures = [
    "tern/luau-jit"
    "tern/devtools"
  ];

  env = {
    CARGO_INCREMENTAL = "0";
    # Leave TERN_BUILD_COMMIT unset to disable self-updates.
    TERN_VERSION = finalAttrs.version;
  };

  # Tests require binary fixtures from cdn.stencil.so (`just assets`) and a GPU.
  doCheck = false;

  postInstall = ''
    mkdir --parents "$out/share/licenses/tern"
    install --mode=644 LICENSE THIRD-PARTY-NOTICES.txt --target-directory="$out/share/licenses/tern"
  ''
  + optionalString (isLinux && stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    # Generate desktop entries (launcher, tern:// URL handler, Open With, XFCE helper)
    # and hicolor PNG icons from Tern's own Linux associations logic.
    XDG_DATA_HOME="$out/share" XDG_DATA_DIRS="" XDG_CONFIG_HOME="$TMPDIR/config" PATH="" \
      "$out/bin/tern" register
  ''
  + optionalString isLinux ''
    mkdir --parents "$out/share/icons/hicolor/scalable/apps"
    install --mode=644 app/tern/assets/icon/tern.svg \
      "$out/share/icons/hicolor/scalable/apps/so.stencil.tern.svg"
  ''
  + optionalString (isDarwin && stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    mkdir --parents "$out/Applications"
    "$out/bin/tern" bundle \
      --exe "$out/bin/tern" \
      --helper "$out/bin/tern-tray" \
      --out "$out/Applications" \
      --version "$version"
    mkdir --parents "$out/Applications/Tern.app/Contents/Resources"
    install --mode=644 LICENSE THIRD-PARTY-NOTICES.txt \
      --target-directory="$out/Applications/Tern.app/Contents/Resources"
    rm --force "$out/bin/tern" "$out/bin/tern-tray"
    ln --symbolic ../Applications/Tern.app/Contents/MacOS/tern "$out/bin/tern"
  '';

  # Patch DT_RUNPATH rather than wrapping LD_LIBRARY_PATH so child shells stay clean.
  postFixup = optionalString isLinux ''
    patchelf --add-rpath "${makeLibraryPath linuxRuntimeLibs}" "$out/bin/tern"
    addDriverRunpath "$out/bin/tern"
  '';

  nativeInstallCheckInputs = [ versionCheckHook ];
  doInstallCheck = true;

  passthru = {
    inherit linuxRuntimeLibs;
  };

  meta = {
    description = "A native multiplexing terminal on the Stencil engine and design system";
    homepage = "https://stencil.so/tern";
    changelog = "https://github.com/stencil-hq/tern/blob/main/app/tern/CHANGELOG.md";
    license = lib.licenses.mit;
    mainProgram = "tern";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
    ];
  };
})
