# Third-party grammars

The build script compiles bat's curated grammar set, as the
[two-face](https://codeberg.org/CosmicHarper/two-face) crate 0.5.2 (tag `v0.5.2+bat-0.26.1`) ships it,
into the grammar dump Tern embeds. Those grammars come from many projects under their own licenses;
two-face lists every one with its license text in `generated/acknowledgements_full.md`, copied
unchanged from that tag as
[`licenses/two-face-acknowledgements_full.md`](licenses/two-face-acknowledgements_full.md) (it
covers bat's themes too, which Tern does not embed).

The grammars vendored in `src/syntaxes/` have their own notice:
[`src/syntaxes/NOTICE.md`](src/syntaxes/NOTICE.md).
