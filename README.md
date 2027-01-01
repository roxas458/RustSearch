# RustSearch

**A lightweight Windows file search application powered by the NTFS Master File Table and USN Journal.**

RustSearch is a native Rust desktop application. It builds a local, disk-backed index of NTFS metadata and updates that index from the NTFS USN change journal. Searches run against the index rather than repeatedly walking the filesystem.

> **Project status:** version 0.1.0, early development. Windows builds have been produced, but the latest source changes still require a fresh Windows build and runtime validation before a stable release can be declared.

## Current features

### Search
- Case-insensitive filename prefix and substring search.
- Search through reconstructed volume-relative paths.
- Absolute drive paths such as `C:\Users\Public` are normalized before matching.
- Search filters: `ext:pdf`, `type:file`, `type:folder`, and `volume:C:`.
- Filter names are case-insensitive; a filter-only query is supported.
- Results are limited to 500 entries per query to keep the interface and metadata work bounded.
- Search is asynchronous, debounced, cancellable, and uses a bounded command queue.

### NTFS indexing
- Discovers local fixed and removable NTFS volumes with drive letters.
- Enumerates the MFT in bounded pages and persists the next file-reference cursor.
- Replays USN change records and stores journal checkpoints atomically with each committed page.
- Handles V2 and V3 filename records using 64-bit and 128-bit file-reference numbers.
- Stores V4 extent records separately because they do not carry filenames.
- Detects invalid journal checkpoints and rebuilds the affected volume index. Volume resets and legacy migrations use bounded-size write transactions.
- Keeps the database on disk at `%LOCALAPPDATA%\RustSearch\index.redb`.
- Reports the stages and row counts of database migration when opening an older index, with a visible progress indicator.

### Windows desktop integration
- Native egui interface with English and Russian UI text.
- Light and dark themes.
- Sortable result columns and adjustable column widths.
- Virtualized results list with keyboard selection and open actions.
- Full-path tooltip and context-menu actions for copying a path or filename.
- File size and last-modified metadata are loaded on a background worker for current results.
- System icons are cached by file type. Individual resource icons are extracted only from `.exe` and `.ico` files.
- Native Windows application and tray icons.
- Single-instance guard and system-tray controls.
- Release executable is configured as a Windows GUI application without a console window.
- UAC elevation is requested because raw NTFS volume access requires elevated permissions on typical Windows installations.

## Search examples

| Query | Meaning |
| --- | --- |
| `report` | Find names containing “report” |
| `name:report` | Find names beginning with “report” |
| `contains:report` | Explicit filename substring search |
| `path:Users\Documents` | Find entries whose reconstructed path contains the relative path |
| `C:\Users\Documents` | Search using an absolute drive path |
| `ext:pdf` | Find PDF files |
| `type:folder` | Folders only |
| `type:file ext:pdf` | PDF files only |
| `volume:C: report` | Search for “report” on drive C: |
| `EXT:PDF TYPE:FILE` | Filters are case-insensitive |

The search box is for names and paths, not file contents. A directory's own size is not displayed; calculating folder sizes would require a separate recursive operation and is intentionally not performed during normal search.

## Build and validate on Windows

Use a recent stable Rust toolchain with the MSVC target and the Windows SDK.

```powershell
cargo check --workspace --all-targets
cargo test --workspace
cargo build -p rustsearch-app --release
```

The manual GitHub Actions workflow checks the workspace, runs regression tests, builds the release executable, then uploads the executable, a ZIP package, and a SHA-256 checksum:

[Run Windows validation](https://github.com/roxas458/RustSearch/actions/workflows/validation.yml)

The workflow is manual; pushes to `main` do not start a build automatically.

## Important limitations

- Fixed and removable local NTFS volumes with drive letters are enumerated. Network shares, non-NTFS filesystems, and NTFS mount points without drive letters are not included.
- Indexing raw NTFS metadata generally requires administrator permission. RustSearch requests elevation at startup.
- **Elevation caution:** the current 0.1.0 application runs its GUI with the elevated token so it can access raw NTFS volumes. Items opened through Windows Shell may cause their associated applications to inherit elevated privileges. Do not use the Open action on untrusted files; isolating indexing in a least-privilege service and launching files through a non-elevated shell broker remains future work.
- Search is limited to 500 results per query.
- File-content search is not implemented.
- File size and modified time are read from the resolved indexed path on the live filesystem for visible search results. Deleted, inaccessible, or temporarily incomplete paths can show a dash; RustSearch does not guess another path for metadata. Search results with an incomplete parent chain remain discoverable by name but do not expose an actionable path until the parent chain is available.
- Directory sizes are not calculated.
- Generic files use Windows type icons. Individual resource icons are attempted only for `.exe` and `.ico` files.
- V4 extent metadata is stored separately and is not exposed as a file-content or allocation-map search feature.
- No installer, automatic updater, or stable public release is provided yet.
- Performance has not been benchmarked against Everything or other native search tools. No zero-CPU or zero-memory claims are made.

## Workspace

| Crate | Responsibility |
| --- | --- |
| `rustsearch-core` | Shared search and directory-path primitives |
| `rustsearch-ntfs` | NTFS volume access, USN parsing, and redb index |
| `rustsearch-app` | Native desktop UI, search and metadata workers, tray integration |

## License

MIT. See [LICENSE](LICENSE).
