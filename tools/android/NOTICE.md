# Third-party components (Android)

Besides Tern's Rust library (`lib/arm64-v8a/libtern.so` or `lib/x86_64/libtern.so`, whose crates THIRD-PARTY-NOTICES.txt lists
from Cargo.lock) and Stencil's own Java (`lib/platform/src/android/java*`), `build.sh` puts these
into the APK, unchanged but for D8 compiling the Java classes into `classes.dex`:

| Component | What | License | Notice |
| --- | --- | --- | --- |
| `libc++_shared.so` | LLVM's libc++ and libc++abi as Android NDK 27.1.12297006 builds them | Apache-2.0 WITH LLVM-exception (and the legacy University of Illinois/NCSA license) | [`libcxx-LICENSE.TXT`](licenses/libcxx-LICENSE.TXT), [`libcxxabi-LICENSE.TXT`](licenses/libcxxabi-LICENSE.TXT) |
| rustls-platform-verifier 0.2.0 (AAR) | The Android half of the `rustls-platform-verifier-android` crate (same project and release, listed with the Rust crates) | MIT OR Apache-2.0 | the crate's, in the Rust section |
| AndroidX WebKit 1.18.0 | WebView profiles | Apache-2.0, The Android Open Source Project | [`Apache-2.0.txt`](licenses/Apache-2.0.txt) |
| kotlin-stdlib 2.2.10 | The Kotlin standard library the verifier runs on | Apache-2.0, © 2010-2024 JetBrains s.r.o. and Kotlin Programming Language contributors; parts derived from GWT and Guava (Apache-2.0), ThreeTen backport (BSD-3-Clause) and Boost (BSL-1.0) | [`kotlin-COPYRIGHT.txt`](licenses/kotlin-COPYRIGHT.txt), [`kotlin-NOTICE.txt`](licenses/kotlin-NOTICE.txt), [`Apache-2.0.txt`](licenses/Apache-2.0.txt), [`kotlin-threetenbp_license.txt`](licenses/kotlin-threetenbp_license.txt), [`kotlin-boost_LICENSE.txt`](licenses/kotlin-boost_LICENSE.txt) |

The libc++ texts are `libcxx/LICENSE.TXT` and `libcxxabi/LICENSE.TXT` of
[llvm-project](https://github.com/llvm/llvm-project) at `llvmorg-18.1.0`
(`461274b81d8641eab64d494accddc81d7db8a09e`), the LLVM 18 the NDK's Clang is built from. The Kotlin
texts are `license/` of [JetBrains/kotlin](https://github.com/JetBrains/kotlin) at `v2.2.10`
(`c448af19ded1b1a4e96e9af6412cd9acb100ce1a`): `COPYRIGHT.txt`, `NOTICE.txt`, `LICENSE.txt` (the
Apache License 2.0, as are its `gwt_license.txt` and `guava_license.txt`), and the
`third_party/threetenbp_license.txt` and `third_party/boost_LICENSE.txt` its `README.md` names for
the standard library's JVM sources.

An APK built with push (`TERN_ANDROID_GOOGLE_SERVICES`, as CI's are when the Firebase configuration
is set) also carries the Firebase Cloud Messaging libraries `build.sh` pins:

| Libraries | License |
| --- | --- |
| `com.google.firebase`: firebase-messaging 24.1.2, firebase-common 21.0.0, firebase-components 18.0.0, firebase-annotations 16.2.0, firebase-installations 17.2.0, firebase-installations-interop 17.1.1, firebase-datatransport 18.2.0, firebase-encoders 17.0.0, firebase-encoders-proto 16.0.0; `com.google.android.datatransport`: transport-api 3.1.0 | Apache-2.0 ([`Apache-2.0.txt`](licenses/Apache-2.0.txt)) |
| `androidx`: core 1.2.0, versionedparcelable 1.1.0, collection 1.1.0, concurrent-futures 1.1.0 (The Android Open Source Project); `com.google.guava`: listenablefuture 1.0 (its POM's parent, guava-parent, names the license) | Apache-2.0 ([`Apache-2.0.txt`](licenses/Apache-2.0.txt)) |
| `com.google.android.gms`: play-services-basement 18.3.0, play-services-tasks 18.1.0, play-services-stats 17.0.2, play-services-cloud-messaging 17.2.0; `com.google.firebase`: firebase-iid-interop 17.1.0, firebase-measurement-connector 19.0.0 | Android Software Development Kit License (<https://developer.android.com/studio/terms.html>), as their POMs state |

Those AARs carry the licenses of the open-source code inside them (`third_party_licenses.txt`);
[`licenses/google-third-party.txt`](licenses/google-third-party.txt) collects them, written by
`third-party-licenses.py` from the AARs `build.sh` caches in `target/android/deps` (rerun it when
the pins change).
