# Changelog

All notable changes to RustSearch are recorded here.

## [0.1.0] — Development

### Improved
- Added visible progress stages for opening, migrating, validating, and finalizing the local redb index.
- Changed legacy-index migration to commit fixed-size 5,000-entry batches, bounding transaction size and temporary memory use.
- Changed volume-index resets to clear entries, postings, tombstones, and extents in bounded transactions after invalidating the volume checkpoint.
- Added a database-opening spinner and progress bar for long migration and verification stages.
- Persisted theme, column widths, and sort preferences shortly after changes, with visible save errors.
- Added regression checks for file-size/time formatting and case-insensitive search highlighting.
- Normalized absolute drive paths before matching against volume-relative indexed paths.
- Made search filter names case-insensitive and kept malformed empty-extension filters as ordinary search text.
- Added regression coverage for absolute-path search and filter-only index queries.
- Added regression coverage ensuring a volume reset cannot remove another volume's entries or checkpoint.
- Reused file-type icon textures and avoided repeated uploads when the icon data is unchanged.
- Limited individual icon extraction to executable and ICO resources; ordinary files use cached type icons.
- Reused a single 1 MiB buffer across MFT pages to avoid repeated large allocations during initial indexing.
- Exposed the reusable MFT page-buffer API to keep the existing background indexing buffer alive across MFT and journal reads.
- Added discovery for removable drive-letter NTFS volumes.
- Reused the initial scan buffer across MFT pages and USN journal reads.
- Added executable version metadata to Windows resources and a ZIP/SHA-256 package to the manual validation workflow.
- Merged incremental metadata updates so already-loaded file details do not disappear between worker notifications.
- Improved error reporting for database-directory creation, UAC refusal, and duplicate application instances.
- Documented that the current elevated GUI can launch associated applications with elevated privileges; a non-elevated launch broker is still required for safe release readiness.
- Localized native Windows file-open error dialogs in English and Russian.
- Removed the potentially incorrect root-level metadata fallback so partial paths cannot display metadata for an unrelated file.
- Prevented incomplete parent chains from appearing as full paths; name matches remain visible, while open, copy-path, and live metadata actions stay disabled until a path resolves.
- Added regression coverage for incomplete parent chains, including retaining name matches while returning no guessed path.
- Corrected the shared directory-path resolver to reject missing parents, cycles, and excessive depth instead of returning partial paths.

### Documentation
- Updated the feature list and search examples to reflect the current implementation.
- Documented current limitations, including drive-letter NTFS volume support, the 500-result cap, and the absence of content search and an installer.
