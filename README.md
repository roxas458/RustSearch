# RustSearch

**Fast, lightweight file search for Windows, powered by native NTFS metadata enumeration.**

RustSearch is an open-source Windows desktop application written in Rust. Its goal is to make filename search feel instantaneous by querying NTFS metadata instead of repeatedly walking directory trees.

> **Development status:** Early development. The initial project scaffold is being established; NTFS enumeration, live journal updates, and the desktop experience are not yet production-ready.

## Goals

- Fast filename and path search on NTFS volumes.
- Low and predictable memory usage.
- Native NTFS metadata enumeration, with no mandatory full-content indexing.
- Incremental change tracking through the NTFS USN journal.
- Responsive search while indexing runs in the background.
- A clean, accessible desktop interface.
- Safe operation: read-only filesystem access; no file contents are modified.

## Planned architecture

| Component | Responsibility |
| --- | --- |
| `rustsearch-core` | Search model, query matching, result types, and shared logic |
| `rustsearch-ntfs` | Windows NTFS volume access, MFT/USN record enumeration, and journal updates |
| `rustsearch-app` | Desktop UI, background tasks, and application lifecycle |

## Platform

- Windows 10 and Windows 11
- NTFS volumes for metadata-based indexing
- Non-NTFS volumes may be supported later through a slower filesystem-walk backend

## Build

A recent stable Rust toolchain with the MSVC target is recommended.

```powershell
cargo build --workspace
cargo test --workspace
```

## Safety and permissions

RustSearch is designed to read filesystem metadata only. Access to some volume metadata may require elevated permissions. The application must explain permission failures clearly and must never silently request administrator privileges.

## License

MIT. See [LICENSE](LICENSE).
