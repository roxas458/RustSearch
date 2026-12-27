//! Shared data models and lightweight filename matching for RustSearch.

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
    pub fn new(raw: &'a str) -> Self {
        Self { raw: raw.trim() }
    }

    pub fn is_empty(self) -> bool {
        self.raw.is_empty()
    }

    pub fn matches(self, entry: &SearchEntry) -> bool {
        self.is_empty()
            || entry.name.to_lowercase().contains(&self.raw.to_lowercase())
            || entry.path.to_lowercase().contains(&self.raw.to_lowercase())
    }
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
}
