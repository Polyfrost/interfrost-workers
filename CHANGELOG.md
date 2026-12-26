# Changelog

## Unreleased

- Add Ornithe, kill Legacy Fabric
- Add `java_version` to `PartialVersionInfo`; `merge_partial_version` prefers it over the game's. Ornithe 1.8.9 profiles now state Java 25.
- Ornithe profiles pass `-XstartOnFirstThread` on macOS.
- Ornithe profiles use the latest Legacy Fabric LWJGL 2 build instead of the one Ornithe pins; a newer release regenerates every profile.
- Bump `CURRENT_ORNITHE_FORMAT_VERSION` to `1` so every Ornithe profile is regenerated with the new field.
- Fabric, Quilt, Ornithe, Forge and NeoForge loader libraries now carry `downloads.artifact` with sha1 and size, so launchers can catch a damaged jar. Each loader manifest carries a `librariesPinned` marker; when it is missing every Fabric, Quilt and Ornithe profile is regenerated once, and Forge and NeoForge profiles are rebuilt 10 per run, first one profile for every library missing from the maven, then profiles with broken natives, then oldest first, until none is left. Legacy Forge profiles no longer list vanilla's natives, so the merge keeps vanilla's working entries. A library no source serves keeps its own url and is not mirrored.

## `1.3.1`

- Fix NeoForge and Forge inconsistently being sorted.
- `Box` the `rust_s3` error type for ease of transport.
- Add the new `logging` field to `VersionInfo` which allows `log4j2` XML to be configured.

## `1.3.0`

- Updated the MSRV and migrate to Rust `2024` edition, with `LazyLock`s.
- Bumped dependencies, no breaking changes.
