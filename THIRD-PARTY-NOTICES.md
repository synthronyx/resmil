# Third-party notices

Resmil itself is licensed under **CC BY-NC-ND 4.0** (see `LICENSE`). That
license covers only the original code and assets authored for this project.
The components listed here keep their own licenses, and those licenses govern
those components — the CC BY-NC-ND terms do not, and legally cannot, override
them.

If you redistribute Resmil or a build of it, you must comply with both this
project's license and the licenses below.

## Vendored, modified: usvg

| | |
|---|---|
| Component | `usvg` 0.23.0, vendored as `usvg-fork/` |
| License | Mozilla Public License 2.0 (MPL-2.0) |
| Upstream | <https://github.com/RazrFalcon/resvg> |

`usvg-fork/` is a modified copy, not pristine upstream. Modifications made for
Resmil (notably clearing the duplicate element id that `<use>` → `<symbol>`
conversion creates, in `src/use_node.rs`) remain under MPL-2.0. The complete
corresponding source for the fork is present in this repository at
`usvg-fork/`, which satisfies MPL-2.0 §3.2. MPL-2.0 is file-level copyleft: it
does not extend to Resmil's own source files, and Resmil's CC BY-NC-ND terms do
not extend to the fork.

## Skia graphics engine

| | |
|---|---|
| Components | `skia-safe` 0.159.0, `skia-bindings` 0.159.0 |
| License | MIT |
| Skia itself | BSD-3-Clause (Google LLC) |
| Upstream | <https://github.com/rust-skia/rust-skia>, <https://skia.org> |

`skia-bindings` links prebuilt Skia binaries. Skia's BSD-3-Clause notice
applies to the Skia code, and its advertising clause must be preserved in
binary distributions. The notices are shipped inside the crate
(`~/.cargo/registry/src/*/skia-bindings-0.159.0/`), and can be reproduced with
`cargo about` or the script below.

## Runtime dependency you supply: ffmpeg

`resmil` does not bundle an encoder. MP4 output is piped to an `ffmpeg`
executable that must be installed and licensed by the deployer.

- ffmpeg builds are typically **LGPL-2.1-or-later**, or **GPL-2.0-or-later**
  when built with GPL-only components. Check `ffmpeg -L` on the binary you ship.
- **H.264/AVC encoding is covered by patent pools** (MPEG-LA / Via LA) in many
  jurisdictions, independent of the software license. Distributing encoded
  video commercially may require a license from the pool. This is a business
  decision for the deployer, not something the Resmil license can grant.

## Rust dependencies

153 transitive crates are linked. All are permissive except the MPL-2.0 fork
noted above:

| Crates | License expression |
|---|---|
| 86 | `MIT OR Apache-2.0` |
| 22 | `MIT` |
| 16 | `MIT/Apache-2.0` (legacy syntax for the same dual grant) |
| 9 | `Apache-2.0 OR MIT` |
| 5 | `Apache-2.0` |
| 3 | `Zlib OR Apache-2.0 OR MIT` |
| 2 | `Unlicense OR MIT` |
| 2 | `BSD-3-Clause` (`bindgen`, `nalgebra`) |
| 2 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` |
| 1 each | `0BSD OR MIT OR Apache-2.0`, `Apache-2.0/MIT`, `ISC`, `MIT OR Zlib OR Apache-2.0`, `(MIT OR Apache-2.0) AND Unicode-3.0`, `MPL-2.0` (`usvg`) |

Enumerate the exact inventory for an SBOM with:

```bash
python3 scripts/third_party_licenses.py            # human-readable table
python3 scripts/third_party_licenses.py --csv      # name,version,license,repository
```

`scripts/third_party_licenses.py` reads `cargo metadata`, so the output always
matches `Cargo.lock`.
