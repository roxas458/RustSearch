//! Shared data models and lightweight search primitives for RustSearch.
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchEntry {
    pub path: String,
    pub name: String,
    pub is_directory: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct SearchQuery<'a> {
    raw: &'a str,
}

impl<'a> SearchQuery<'a> {
    pub fn new(raw: &'a str) -> Self { Self { raw: raw.trim() } }
    pub fn is_empty(self) -> bool { self.raw.is_empty() }

    pub fn matches(self, entry: &SearchEntry) -> bool {
        if self.is_empty() { return true; }
        entry.name.to_lowercase().contains(&self.raw.to_lowercase())
            || entry.path.to_lowercase().contains(&self.raw.to_lowercase())
    }
}

/// Minimal metadata needed to resolve a file's parent chain.
/// The NTFS file reference number is volume-scoped and must not be mixed
/// between volumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryRecord {
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub name: String,
    pub is_directory: bool,
}

/// Resolves paths lazily from parent file reference numbers. This avoids
/// storing a duplicate full path string for every indexed file.
#[derive(Debug, Default)]
pub struct DirectoryIndex {
    records: HashMap<u64, DirectoryRecord>,
}

impl DirectoryIndex {
    pub fn insert(&mut self, record: DirectoryRecord) {
        self.records.insert(record.file_reference_number, record);
    }

    pub fn get(&self, file_reference_number: u64) -> Option<&DirectoryRecord> {
        self.records.get(&file_reference_number)
    }

    /// Returns a path relative to the volume root. A missing parent, a cycle,
    /// or an excessive depth yields None instead of looping indefinitely.
    pub fn resolve_path(&self, file_reference_number: u64) -> Option<String> {
        const MAX_DEPTH: usize = 1024;
        let mut current = file_reference_number;
        let mut visited = std::collections::HashSet::new();
        let mut parts = Vec::new();

        for _ in 0..MAX_DEPTH {
            if current == 0 { break; }
            if !visited.insert(current) { return None; }
            let record = self.records.get(&current)?;
            if !record.name.is_empty() { parts.push(record.name.as_str()); }
            if record.parent_file_reference_number == current { break; }
            current = record.parent_file_reference_number;
        }

        if current != 0 && !self.records.contains_key(&current) {
            // The final parent may be the NTFS root record, which is not
            // necessarily emitted in a filtered MFT range.
            if parts.is_empty() { return None; }
        }
        parts.reverse();
        Some(parts.join("\\"))
    }

    pub fn len(&self) -> usize { self.records.len() }
    pub fn is_empty(&self) -> bool { self.records.is_empty() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> SearchEntry {
        SearchEntry {
            path: String::from(r"C:\Users\Public\Documents\Report.PDF"),
            name: String::from("Report.PDF"),
            is_directory: false,
            size: 1024,
        }
    }

    #[test]
    fn matches_name_case_insensitively() {
        assert!(SearchQuery::new("report").matches(&entry()));
    }

    #[test]
    fn matches_full_path() {
        assert!(SearchQuery::new("public\\documents").matches(&entry()));
    }

    #[test]
    fn empty_query_matches_every_entry() {
        assert!(SearchQuery::new("  ").matches(&entry()));
    }

    #[test]
    fn unrelated_query_does_not_match() {
        assert!(!SearchQuery::new("music").matches(&entry()));
    }

    #[test]
    fn resolves_parent_chain_without_full_path_storage() {
        let mut index = DirectoryIndex::default();
        index.insert(DirectoryRecord { file_reference_number: 1, parent_file_reference_number: 1, name: String::new(), is_directory: true });
        index.insert(DirectoryRecord { file_reference_number: 2, parent_file_reference_number: 1, name: "Users".into(), is_directory: true });
        index.insert(DirectoryRecord { file_reference_number: 3, parent_file_reference_number: 2, name: "notes.txt".into(), is_directory: false });
        assert_eq!(index.resolve_path(3).as_deref(), Some("Users\\notes.txt"));
    }

    #[test]
    fn detects_parent_cycles() {
        let mut index = DirectoryIndex::default();
        index.insert(DirectoryRecord { file_reference_number: 10, parent_file_reference_number: 11, name: "a".into(), is_directory: true });
        index.insert(DirectoryRecord { file_reference_number: 11, parent_file_reference_number: 10, name: "b".into(), is_directory: true });
        assert_eq!(index.resolve_path(10), None);
    }
}
