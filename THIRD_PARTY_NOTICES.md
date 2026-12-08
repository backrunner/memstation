# Third-party notices

MemStation's original source code and brand assets are licensed under Apache-2.0.
Dependencies and third-party assets retain their own licenses; the project license
does not replace those terms.

## Bundled font

- **IBM Plex Sans**, Latin variable WOFF2, Google Fonts v23.
- Copyright © 2017 IBM Corp. with Reserved Font Name "Plex".
- License: **SIL Open Font License 1.1**.
- Files, source URL and license: [apps/manager/static/fonts](apps/manager/static/fonts).

Retain the font's [copyright and license notice](apps/manager/static/fonts/OFL-IBM-Plex-Sans.txt)
when redistributing Manager or its static assets.

## Dependencies

Rust crates are recorded in [Cargo.toml](apps/server/Cargo.toml) and `apps/server/Cargo.lock`;
JavaScript packages are recorded in the workspace manifests and `pnpm-lock.yaml`.
Their upstream copyright notices, licenses and applicable NOTICE files remain in
effect when distributing source, binaries or container images that include them.

The repository's Rust workspace and Manager production package entries use permissive
licenses alongside MPL-2.0 components (for example [`lightningcss`](https://github.com/parcel-bundler/lightningcss/tree/v1.33.0)
and dual-licensed [`dompurify`](https://github.com/cure53/DOMPurify/tree/3.4.17)).
Recheck resolved crates and npm packages and preserve their actual license/NOTICE files when
packaging a release. Changes to MPL-covered files retain their applicable source
and notice obligations; even unchanged MPL components require source-availability
information when distributed in executable form. The links above identify the
corresponding upstream sources. See the [Mozilla FAQ](https://www.mozilla.org/en-US/MPL/2.0/FAQ/)
and [publication scope](docs/guides/open-source.md).

## Models and services

Model weights, Ollama downloads and hosted model accounts are not bundled with the
repository. The MemStation license does not grant rights to third-party models,
datasets or API services. Review their own terms for your chosen deployment.

## Evaluation datasets

- The repository's [native golden dataset and small synthetic adapter fixtures](apps/server/tests/eval/testdata)
  are distributed with MemStation under Apache-2.0. The LOCOMO-shaped and
  LongMemEval-shaped fixture filenames identify a format, not bundled upstream data.
- **LOCOMO** is external data from [Snap Research](https://github.com/snap-research/locomo),
  licensed under **CC BY-NC 4.0** as reviewed on 2026-09-09. Raw LOCOMO data is not
  bundled with MemStation and is not covered by the project's Apache license.
- Other externally downloaded datasets, including LongMemEval, remain subject to
  their upstream terms. Adapters do not relicense those datasets.

Keep downloaded datasets and evaluation artifacts outside source control. See the
[evaluation guide](apps/server/tests/eval/README.md) for dataset policies and
methodology.
