# OpenUSD Format-Aware Layer Cache Seam Patch

Source: `crates/openusd` from [mxpv/openusd](https://github.com/mxpv/openusd),
revision `29e87dd149aba54dd9f2bd400bf86e9504d46dfc` (verified identical to tag `v0.9.0`).
License: MIT except `src/usd/core_schemas.rs` (TOST-1.0, see `third-party/`).
`Cargo.toml` expands the upstream workspace package metadata, dependency versions, and rust lints at that exact revision.

## Patched Files (Zero `unsafe`, Non-Breaking)

1. `src/ar.rs` (`pub trait Resolver`):
   - Adds a defaulted trait method `open_layer_cache(&self, _resolved_path: &ResolvedPath) -> Option<AssetBuffer>` returning `None` by default.
   - Allows a resolver to supply a qualified, immutable binary cache buffer (e.g. `usdc` crate bytes) for a canonical `.usda` layer without changing logical identity, `resolved_path()` anchoring, or `modification_timestamp()`.
2. `src/sdf/layer_registry.rs`:
   - Forwards `open_layer_cache` in `impl ar::Resolver for LayerRegistry`.
   - In `LayerRegistry::read`, when the resolved path extension is `.usda`, queries `resolver.open_layer_cache(&resolved)` and accepts the decoded `LayerData` only when `Self::read_bytes` matches the `"usdc"` format (`CrateData::open(bytes, true)`).
   - Preserves the canonical `identifier`, `resolved` (`.usda` relative asset anchor), and `format: Some(&USDA)` so `Layer::save()` continues writing canonical USDA text.
   - Falls back transparently to `format.read(resolver, &resolved)?` when `open_layer_cache` returns `None`, non-`usdc` bytes, or corrupt/undecodable crate bytes.
3. `src/sdf/layer.rs`:
   - Adds `Layer::export_as_usda(&self, filename: impl AsRef<str>) -> Result<(), ExportError>` beside `Layer::export`, writing through `LayerRegistry::find_by_id("usda")` and `tf::SafeOutputFile` so canonical `.usd` text exports retain the exact same symlink-target replacement, Unix mode / Windows DACL preservation, and `sync_all()` durability before atomic rename as `Layer::export`.

## Invariants & Removal Gate

- No `unsafe` code added; crate-level `unsafe_code = "deny"` remains enforced.
- `src/usd/core_schemas.rs` and `third-party/{LICENSE,NOTICE.txt}` remain byte-for-byte identical to upstream `29e87dd`.
- Existing `DefaultResolver` and all existing `Resolver` implementations are unaffected (`open_layer_cache` defaults to `None`).
- Remove this vendored override once an upstream `mxpv/openusd` release exposes an equivalent format-aware backing decoder seam preserving canonical `.usda` logical identity, relative asset anchor, and canonical USDA write format, plus explicit `SafeOutputFile`-backed USDA export for `.usd` paths, and all format-aware layer binding integration tests pass against that upstream revision.
