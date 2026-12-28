# Third-party notices

libfpv for ELDEN RING (`libfpv_eldenring.dll`) is MIT-licensed (`LICENSE`;
`LICENSE-libfpv_eldenring.txt` in the release archive).
It is built with, or ships next to, the following. See `docs/LICENSING.md`
for how they fit together.

## Shipped next to the mod

- **libfpv 1.14.0** (`libfpv.dll`, client side of the split build):
  MIT or GPL-3.0-or-later. https://github.com/hammerill/libfpv
- **libfpv-server 1.14.0** (`libfpv-server.exe`), with **Betaflight** and
  **SimITL**, and `libfpv-fonts/`, `libfpv-presets/`: GPL-3.0-or-later.
  Source: https://github.com/hammerill/libfpv/releases/tag/v1.14.0
  (`libfpv-1.14.0-source.tar.gz`).
- **libfpv's quad5 drone model** (`libfpv-models/quad5.obj`, `quad5.mtl`,
  `quad5.json`), from `docs/models/quad5` at libfpv's v1.14.0 tag:
  GPL-3.0-or-later. Read by the mod at run time, not built into it.
  Source: https://github.com/hammerill/libfpv/tree/v1.14.0/docs/models
  (`make_models.py` generates them).

## Compiled into the mod

The license texts are in `THIRD_PARTY_LICENSES.txt` in the release archive
(`tools/licenses.ps1` writes it).

- **fromsoftware-rs** (`eldenring`, `fromsoftware-shared`,
  `fromsoftware-shared-macros`, `fromsoftware-shared-stl`), rev
  `8f76807d4bb5df9e71cedf35592a12cb11c7888c`,
  https://github.com/vswarte/fromsoftware-rs: under the repository's
  `LICENSE-MIT-NON-AI` / `LICENSE-ASL2-NON-AI` (MIT and Apache-2.0 with
  added restrictions against use in machine-learning training datasets).
  Copyright (c) 2025 Vincent Swarte and contributors.
- **retour** 0.3 (BSD-2-Clause), with **libudis86-sys** (MIT, bundles
  udis86, BSD-2-Clause), **region**, **mmap-fixed-fixed**, **slice-pool2**
  (MIT).
- **windows**, **windows-core** and the other windows-rs crates
  (MIT or Apache-2.0), Microsoft.
- **glam** (MIT or Apache-2.0).
- The **Rust standard library** (MIT or Apache-2.0).
- **pelite**, **dataview** (MIT); **vtable-rs** (MIT); **from-singleton**
  (MIT or Apache-2.0); **undname** (Apache-2.0 WITH LLVM-exception);
  **bitfield**, **bitflags**, **thiserror**, **num_enum**, **encoding_rs**
  ((Apache-2.0 OR MIT) AND BSD-3-Clause), **smallvec**, **arrayvec**,
  **once_cell**, **libc**, **fxhash**, **byteorder**, **memchr**,
  **generic-array**, **typenum**, **nonmax**, **bumpalo**, **cfg-if**,
  **core_detect**, **no-std-compat**, **scopeguard**, **simdutf8**,
  **winapi** (MIT and/or Apache-2.0 or Unlicense, as each crate states).

Build-only (not in the DLL): embed-resource, cc, vswhom, winreg, proc-macro
crates (syn, quote, proc-macro2), toml crates.

Regenerate this list after dependency changes with
`cargo metadata --format-version 1` (see `docs/LICENSING.md`).
