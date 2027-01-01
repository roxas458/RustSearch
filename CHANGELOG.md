# Changelog

All notable changes to RustSearch are recorded here.

## [0.1.0] — Development

### Improved
- Added visible progress stages for opening, migrating, validating, and finalizing the local redb index.
- Added a database-opening spinner and progress bar for long migration and verification stages.
- Normalized absolute drive paths before matching against volume-relative indexed paths.
- Made search filter names case-insensitive and kept malformed empty-extension filters as ordinary search text.
- Added regression coverage for absolute-path search and filter-only index queries.
- Reused file-type icon textures and avoided repeated uploads when the icon data is unchanged.
- Limited individual icon extraction to executable and ICO resources; ordinary files use cached type icons.
- Reused a single 1 MiB buffer across MFT pages to avoid repeated large allocations during initial indexing.
- Added discovery for removable drive-letter NTFS volumes.
- Merged incremental metadata updates so already-loaded file details do not disappear between worker notifications.
- Improved error reporting for database-directory creation, UAC refusal, and duplicate application instances.
- Removed the potentially incorrect root-level metadata fallback so partial paths cannot display metadata for an unrelated file.

### Documentation
- Updated the feature list and search examples to reflect the current implementation.
- Documented current limitations, including fixed drive-letter NTFS volumes, the 500-result cap, and the absence of content search and an installer.
