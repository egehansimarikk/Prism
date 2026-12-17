# Why Prism carries this crate

Slint creates this crate's `wl_data_device` as soon as its event loop exists. A
compositor may send a drag to only one data device per client, and KWin picks
that first one, so a second data device of Prism's own never hears of files
dragged onto its windows. Drag and drop therefore has to live here.

Changes against crates.io 0.7.3:

- `src/dnd.rs` (new): `text/uri-list` drags are accepted (copy only), read
  without blocking and reported to a handler Prism registers.
- `src/state.rs`: the four empty drag callbacks call into `dnd.rs`; `State` has a
  `drag` field.
- `src/lib.rs`: `pub mod dnd;`.
- `Cargo.toml`: examples and dev-dependencies dropped.

When Slint moves to another version of this crate, port these to it, or the
`[patch]` in Prism's `Cargo.toml` stops applying (Cargo warns about it).
