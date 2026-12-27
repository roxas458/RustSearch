# RustSearch

**Fast, lightweight Windows file search powered by NTFS metadata.**

RustSearch is an open-source Rust desktop application aiming for instant filename lookup with a disk-backed index and incremental updates from the NTFS USN Journal.

> **Development status:** Early 0.1.0 development. Native NTFS enumeration, a transactional on-disk B-tree index, prefix search, and a background MFT/USN synchronization loop have been connected. The Windows runtime has not yet been manually built or validated.

## Implemented

- Native discovery of fixed NTFS drive-letter volumes, including volume serial numbers.
- Paged `FSCTL_ENUM_USN_DATA` MFT enumeration.
- `FSCTL_QUERY_USN_JOURNAL` and `FSCTL_READ_USN_JOURNAL` access.
- Bounds-checked USN_RECORD_V2 parsing and Unicode filename support.
- Bounds-checked USN_RECORD_V3 parser with 128-bit file identifiers and a separate lossless 128-bit on-disk record table API.
- USN_RECORD_V4 extent parser and separate extent storage API (V4 has no filename field); stale USNs are ignored.
- Transactional redb storage: primary file-reference table, filename-prefix B-tree, trigram postings, path-component postings, and per-volume checkpoints.
- Lazy path reconstruction from parent file references; full paths are not duplicated for every row.
- Atomic application of each USN page together with its cursor.
- Create/update, delete, and paired rename-new-name handling with stale secondary-key removal.
- Journal ID and lowest-valid-USN checks to detect rollover and request a safe rebuild.
- Persistent MFT-completion marker and next-FRN cursor so interrupted first scans resume from their last committed page after restart.
- Case-insensitive filename-prefix search through an on-disk B-tree range.
- `name:` prefix, `contains:` filename-substring, and `path:` query modes. Filename substring lookup uses an on-disk trigram posting table; path lookup narrows candidates by the final component using an on-disk posting table, then verifies the reconstructed path lazily.
- GUI search results connected to the live index, with asynchronous queries, resolved relative paths, drive-letter labels, Explorer open/select actions, and result context menus for copying names and paths.
- Background MFT indexing and native blocking USN Journal change waits, separate from the GUI thread.
- Active GUI search is automatically resubmitted after a committed live USN update.
- Debounced GUI search, bounded one-slot command queue, and asynchronous result delivery to avoid accumulating stale queries.
- Bounded two-thread Rayon pool and short pauses between MFT pages.

## Current limitations

- V3 records can be stored losslessly through a separate 128-bit table API, but the live MFT/USN reader and GUI search pipeline still consume V2 records only. The existing V2 index has not yet been migrated to the 128-bit schema. V4 extents are stored separately and are not yet correlated with file metadata or exposed in search.
- File-content search is not implemented. Filename prefix and substring queries are supported.
- Path postings currently index each entry name as a component, not a fully materialized ancestor-to-descendant inverted map. Queries are narrowed by their final component and then verified against lazily reconstructed paths; broad directory queries may not yet return every descendant.
- Non-drive-letter NTFS mount points and removable/non-fixed volumes are not enumerated.
- Journal rollover triggers a rebuild on the next synchronization pass; a full recovery UX is still needed.
- Access to raw NTFS volume metadata may require running with suitable Windows permissions.
- Live synchronization uses blocking `FSCTL_READ_USN_JOURNAL` requests with a one-second timeout and `bytes_to_wait_for`, rotating across mounted volumes without fixed-interval filesystem polling.
- Parent-directory rename correctness relies on lazy FRN path reconstruction; descendant path postings are not yet fully denormalized.
- V3 and V4 writes are atomic per submitted batch, but the live V2 pipeline still writes per USN page. An opt-in ignored stress test now generates one million synthetic V3 records in 10,000-record batches; it has not been run. RAM profiling and comparative performance measurements remain outstanding.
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
