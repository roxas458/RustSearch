# RustSearch

**Fast, lightweight Windows file search powered by NTFS metadata.**

RustSearch is an open-source Rust desktop application aiming for instant filename lookup with a disk-backed index and incremental updates from the NTFS USN Journal.

> **Development status:** Early 0.1.0 development. Native NTFS enumeration, a transactional on-disk B-tree index, prefix search, and a background MFT/USN synchronization loop have been connected. The Windows runtime has not yet been manually built or validated.

## Implemented

- Native discovery of fixed NTFS drive-letter volumes, including volume serial numbers.
- Paged `FSCTL_ENUM_USN_DATA` MFT enumeration.
- `FSCTL_QUERY_USN_JOURNAL` and `FSCTL_READ_USN_JOURNAL` access.
- Bounds-checked USN_RECORD_V2 parsing and Unicode filename support.
- Transactional redb storage: primary file-reference table, filename-prefix B-tree, trigram postings, and per-volume checkpoints.
- Lazy path reconstruction from parent file references; full paths are not duplicated for every row.
- Atomic application of each USN page together with its cursor.
- Create/update, delete, and paired rename-new-name handling with stale secondary-key removal.
- Journal ID and lowest-valid-USN checks to detect rollover and request a safe rebuild.
- Persistent MFT-completion marker and next-FRN cursor so interrupted first scans resume from their last committed page after restart.
- Case-insensitive filename-prefix search through an on-disk B-tree range.
- `name:` prefix, `contains:` filename-substring, and `path:` substring query modes. Filename substring lookup uses an on-disk trigram posting table; path lookup remains a bounded-memory scan with lazy parent-FRN resolution.
- GUI search results connected to the live index, with asynchronous queries, resolved relative paths, drive-letter labels, Explorer open/select actions, and result context menus for copying names and paths.
- Background MFT indexing and native blocking USN Journal change waits, separate from the GUI thread.
- Debounced GUI search, bounded one-slot command queue, and asynchronous result delivery to avoid accumulating stale queries.
- Bounded two-thread Rayon pool and short pauses between MFT pages.

## Current limitations

- USN_RECORD_V3/V4 are not implemented yet; unsupported record versions are skipped.
- Filename search is prefix-based; arbitrary filename substring matching and file-content search are not implemented.
- `path:` currently scans the on-disk name index and resolves paths per candidate. It is memory-bounded but slower than the filename-prefix B-tree path; a dedicated path-component index is a future optimization.
- Non-drive-letter NTFS mount points and removable/non-fixed volumes are not enumerated.
- Journal rollover triggers a rebuild on the next synchronization pass; a full recovery UX is still needed.
- Access to raw NTFS volume metadata may require running with suitable Windows permissions.
- Live synchronization uses blocking `FSCTL_READ_USN_JOURNAL` requests with a one-second timeout and `bytes_to_wait_for`, rotating across mounted volumes without fixed-interval filesystem polling.
- A dedicated path-component postings index remains future work; `path:` still uses a bounded-memory scan.
- No performance claims are made until manual Windows measurements are completed.

## Architecture

| Crate | Responsibility |
| --- | --- |
| `rustsearch-core` | Search primitives and parent-reference path model |
| `rustsearch-ntfs` | Windows volume access, MFT/USN parsing, redb index and checkpoint validation |
| `rustsearch-app` | egui desktop UI, asynchronous search, and background synchronization |

## Manual build (not run automatically)

Use a recent stable Rust toolchain with the MSVC target on Windows.

```powershell
cargo check --workspace
cargo test --workspace
cargo run -p rustsearch-app
```

GitHub Actions build workflows are intentionally disabled. Builds and tests are run only when explicitly requested.

## Data location

The local database is stored at `%LOCALAPPDATA%\\RustSearch\\index.redb`.

## License

MIT. See [LICENSE](LICENSE).
