# RustSearch

**Fast, lightweight file search for Windows, powered by native NTFS metadata enumeration.**

RustSearch is an open-source Windows desktop application written in Rust. Its goal is to make filename search feel instantaneous by querying NTFS metadata instead of repeatedly walking directory trees.

> **Development status:** Early development (0.1.0). The native NTFS backend now contains volume discovery, paged MFT enumeration, USN journal query/read primitives, a compact append-only metadata store, and safe USN v2 parsing. The desktop UI is still a shell and is not connected to the index yet.

## Current implementation

- [x] Rust workspace with separate core, NTFS backend, and desktop app crates.
- [x] Case-insensitive name/path matching primitives.
- [x] NTFS volume discovery for fixed drive-letter volumes.
- [x] Native Windows volume handles and page-based `FSCTL_ENUM_USN_DATA` MFT enumeration.
- [x] Parallel parsing of bounded MFT pages using Rayon.
- [x] USN journal metadata query and incremental page reader.
- [x] Resumable MFT cursor data and cancellation between enumeration pages.
- [x] Parent-reference path resolution primitives with cycle/depth protection.
- [x] Append-only disk index writer with checkpoint header.
- [x] Bounds-checked USN_RECORD_V2 parser and Unicode tests.
- [ ] Recovery and compaction of interrupted index writes.
- [ ] Complete USN change application, rename/delete handling, and journal-reset recovery.
- [ ] Full support for USN_RECORD_V3/V4 and non-drive-letter NTFS mount points.
- [ ] Connect the index and search engine to the desktop UI.
- [ ] Real Windows runtime validation and performance measurements.

## Planned architecture

| Component | Responsibility |
| --- | --- |
| `rustsearch-core` | Search models, matching, and parent-reference path resolution |
| `rustsearch-ntfs` | Windows volume access, MFT/USN parsing, enumeration, and disk index |
| `rustsearch-app` | Desktop UI, background tasks, and application lifecycle |

## Platform

- Windows 10 and Windows 11
- NTFS volumes for metadata-based indexing
- Non-NTFS volumes are not indexed by the native backend yet

## Manual build

A recent stable Rust toolchain with the MSVC target is recommended.

```powershell
cargo check --workspace
cargo test --workspace
cargo run -p rustsearch-app
```

Builds and tests are currently run manually on request. No GitHub Actions build workflow is configured.

## Safety and permissions

RustSearch is designed to read filesystem metadata only. Access to volume metadata may require administrator privileges depending on Windows version and volume policy. RustSearch must explain access failures clearly and must never silently elevate itself.

## License

MIT. See [LICENSE](LICENSE).
