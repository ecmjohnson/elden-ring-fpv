# Licensing

Kept up to date with every dependency change, so a release can go out
without a licensing review from scratch.

## Summary

| Part | License | Where it comes from | Shipped in a release? |
|---|---|---|---|
| The mod (`libfpv_eldenring.dll`, this repository) | MIT (`LICENSE`) | this repository | yes |
| `libfpv.dll` (libfpv's client, split build) | MIT **or** GPL-3.0-or-later (`LICENSE-MIT`, `LICENSE`) | libfpv v1.14.0 release, `libfpv-1.14.0-win64-split.zip` | yes |
| `libfpv-server.exe` (Betaflight + SimITL + libfpv's server) | GPL-3.0-or-later | libfpv v1.14.0 portable runtime, folder `1.14.0/` | yes, or players install the libfpv runtime |
| `libfpv-fonts/`, `libfpv-presets/` | GPL-3.0-or-later (their own `LICENSE.txt`) | same | same |
| `libfpv-models/quad5.obj`, `.mtl`, `.json` (the drone model) | GPL-3.0-or-later (libfpv's `LICENSE`: `docs/models` is not among the files libfpv also offers under MIT) | libfpv's repository at tag v1.14.0, `docs/models/quad5/` | yes, as separate files the mod reads at run time (like the fonts and presets), never built into the DLL |
| fromsoftware-rs (`eldenring`, `fromsoftware-shared`) | MIT NON-AI / Apache NON-AI (see below) | git, rev `8f76807d4bb5df9e71cedf35592a12cb11c7888c` | compiled into the mod's DLL |
| other Rust crates | MIT / Apache-2.0 / BSD (see `THIRD_PARTY_NOTICES.md`) | crates.io | compiled into the mod's DLL |

## Why the mod can be MIT

libfpv embeds Betaflight (GPL-3.0), so a mod linking the single-library
build must be GPL-compatible. This mod uses libfpv's **split build**
instead: Betaflight and SimITL run in `libfpv-server.exe`, a separate
program, and the `libfpv.dll` the game loads is libfpv's client side,
which is under MIT as well as the GPL
(libfpv's `docs/PUBLISHING.md`, "Licensing"). The libfpv v1.14.0
release publishes only split builds for Windows, which made the choice for
us anyway.

That matters here because fromsoftware-rs adds restrictions the GPL does
not allow (next section). A GPL-3.0 mod could not include it; an MIT mod
can, with its terms passed on.

## fromsoftware-rs and its NON-AI terms

The crates' `Cargo.toml` says `MIT OR Apache-2.0`, but since 2026-10-12 the
repository's license files are `LICENSE-MIT-NON-AI` and
`LICENSE-ASL2-NON-AI`. Both add restrictions against using the software in
datasets for training machine learning models. They don't restrict using
the crates in a mod. A release must:

- include both license texts with the binary (`THIRD_PARTY_NOTICES.md`
  points to them; `THIRD_PARTY_LICENSES.txt` has them);
- not relicense that code under the GPL (it isn't: the mod is MIT).

If the mod ever moves to GPL-3.0 (for example to link a non-split libfpv),
fromsoftware-rs has to go or its authors have to grant other terms.

## What a release ZIP must contain

`tools/package.ps1` puts all of it into the archive's `libfpv` folder:

- `LICENSE` of this repository (as `LICENSE-libfpv_eldenring.txt`);
- `THIRD_PARTY_NOTICES.md`, plus the license texts of everything compiled
  into the DLL, fromsoftware-rs's two among them
  (`THIRD_PARTY_LICENSES.txt`, written by `tools/licenses.ps1`);
- libfpv's `LICENSE-MIT` (as `libfpv.LICENSE-MIT.txt`) for `libfpv.dll`;
- if the server is bundled: libfpv's `LICENSE` (GPL-3.0, as
  `libfpv.LICENSE.txt`), the fonts' and presets' own `LICENSE.txt`, and a
  link to the exact libfpv source (the v1.14.0 release's
  `libfpv-1.14.0-source.tar.gz`, which holds Betaflight's and SimITL's
  source too);
- no game files, extracted assets or decompiled code (there are none: the
  mod draws nothing from the game's archives).

`tools/deploy.ps1` already copies `LICENSE`, `LICENSE-MIT` and the mod's
license next to the DLLs in the Mod Engine folder.

## Not in the mod

- Only `1.14.0/libfpv-server.exe`, `libfpv-fonts/` and `libfpv-presets/` are
  taken from libfpv's runtime; `tools/fetch_libfpv.ps1` extracts nothing else.
- The drone model is data the mod opens at run time from `libfpv-models/`;
  no part of it is compiled into `libfpv_eldenring.dll` (`src/drone3d.rs`
  parses the OBJ when the first chase or LOS frame needs it). Without the
  folder the mod draws no model and logs why.
- Mod Engine 3 and Mod Engine 2 are not part of the mod; players get them
  from their own releases. `elden-ring-fpv.me3` is the mod's own file, a
  profile for the former.
