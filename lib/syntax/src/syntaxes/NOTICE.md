# Third-party grammars

These grammars are vendored or derived from other projects; each file's header says how it was
changed. The files in `licenses/` are verbatim copies of the upstream license files, taken at the
commit listed.

| Grammar | Upstream | License | Notice |
| --- | --- | --- | --- |
| `CMake.sublime-syntax`, `CMakeCommands.sublime-syntax` | [zyxar/Sublime-CMakeLists](https://github.com/zyxar/Sublime-CMakeLists) `2560a080b3b7dcdb05e17ee85b2171776e84b8c1` (1.2.2) | MIT, © 2012-2020 The Sublime CMake authors | [`Sublime-CMakeLists-LICENSE.txt`](licenses/Sublime-CMakeLists-LICENSE.txt) |
| `Gleam.sublime-syntax` | [digitalcora/sublime-text-gleam](https://github.com/digitalcora/sublime-text-gleam) `c864e9c94972506047a509ee00d108d001184703` | Apache-2.0, © Cora Grant (no NOTICE file upstream) | [`sublime-text-gleam-LICENSE.txt`](licenses/sublime-text-gleam-LICENSE.txt) |
| `Kotlin.sublime-syntax` | [guille/sublime-kotlin](https://github.com/guille/sublime-kotlin) `c353694169c047bd746c93c214289fc52d152cae` | Unlicense (public domain) | [`sublime-kotlin-LICENSE.txt`](licenses/sublime-kotlin-LICENSE.txt) |
| `Markdown.sublime-syntax`, `GitIgnore.sublime-syntax` | [sublimehq/Packages](https://github.com/sublimehq/Packages) `759d6eed9b4beed87e602a23303a121c3a6c2fb3` | Packages license (permission to copy, use, modify, sell and distribute) | [`sublimehq-Packages-LICENSE.txt`](licenses/sublimehq-Packages-LICENSE.txt) |
| `Markdown.sublime-syntax` (bat's patch) | [sharkdp/bat](https://github.com/sharkdp/bat) v0.26.1 `979ba22628bc9d8171f2cffca2bd5c90c9fc0a9e` | MIT (bat is MIT OR Apache-2.0), © 2018-2023 bat-developers | [`bat-LICENSE-MIT.txt`](licenses/bat-LICENSE-MIT.txt) |
| `Rust.sublime-syntax` | [sublimehq/Packages](https://github.com/sublimehq/Packages) `7f74b54967118d74d7e2d439b19c526c025ea6b5` `Rust/` | MIT (`Rust/LICENSE.txt`, which overrides the Packages license for that folder) | [`sublimehq-Packages-Rust-LICENSE.txt`](licenses/sublimehq-Packages-Rust-LICENSE.txt) |
| `Mermaid.sublime-syntax` | [SublimeText/Mermaid](https://github.com/SublimeText/Mermaid) `a5c6d45d1b0a99f8d4e0fdb2b5ccd7fd07809859` | MIT, © 2017 Peng Wang | [`SublimeText-Mermaid-LICENSE.txt`](licenses/SublimeText-Mermaid-LICENSE.txt) |
| `Nix.sublime-syntax` | [wmertens/sublime-nix](https://github.com/wmertens/sublime-nix) `48c497c709c66a2fb118c534a8de8e4e1c4c401d` | MIT, © 2016 Wout Mertens | [`sublime-nix-LICENSE.txt`](licenses/sublime-nix-LICENSE.txt) |
| `TypeScript.sublime-syntax`, `TypeScriptReact.sublime-syntax` | [microsoft/TypeScript-TmLanguage](https://github.com/microsoft/TypeScript-TmLanguage) `eeeb0dc4daa8793b8227bb3b34ddfc267c85fd81` | MIT, © Microsoft Corporation | [`TypeScript-TmLanguage-LICENSE.txt`](licenses/TypeScript-TmLanguage-LICENSE.txt) |
| (as shipped by) | [microsoft/TypeScript-Sublime-Plugin](https://github.com/microsoft/TypeScript-Sublime-Plugin) `ba45efd058df5111837e30fb9598cfc8cbd51095` (no NOTICE file upstream) | Apache-2.0, Microsoft | [`TypeScript-Sublime-Plugin-LICENSE.txt`](licenses/TypeScript-Sublime-Plugin-LICENSE.txt) |
| (converted by) | [sharkdp/bat](https://github.com/sharkdp/bat) `af7e2817b2f0be12caecf92f906b771c8308a42c` | MIT (bat is MIT OR Apache-2.0), © 2018-2023 bat-developers | [`bat-LICENSE-MIT.txt`](licenses/bat-LICENSE-MIT.txt) |

`Astro.sublime-syntax` composes the TypeScript grammar above with syntect's HTML. The other grammars
here (ARM64 Assembly, Blade, CUDA, HLSL, INI, LLVM IR, Metal, PTX, TLA+, WGSL, sklang, x86 Assembly) are
Stencil's own.
