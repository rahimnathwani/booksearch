//! One indexed ebook.

use crate::search::Haystack;
use std::{collections::BTreeMap, path::Path};

/// Metadata key under which the indexer records why a book has no metadata.
/// Keys starting with `_` are never shown as book details.
pub const STATUS_KEY: &str = "_indexer_status";

#[derive(Debug, Clone, Default)]
pub struct Book {
    /// Relative to the library root, which is also the primary key in the index.
    pub path: String,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: u64,
    pub title: String,
    pub author: String,
    /// Everything else the parser reported, keyed as Calibre's `ebook-meta` prints it.
    pub metadata: BTreeMap<String, String>,
    /// Cover image path, relative to the library root.
    pub cover: Option<String>,
    /// Derived from the fields above and not stored; see [`Book::prepare`].
    pub haystack: Haystack,
}

impl Book {
    /// Rebuild the derived search data. Call after creating or changing a book and before
    /// it is searched or sorted.
    pub fn prepare(&mut self) {
        self.haystack = Haystack::new(self.display_title(), &self.author, self.file_name());
    }

    pub fn file_name(&self) -> &str {
        Path::new(&self.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.path)
    }

    /// The title, or the file name for books without one.
    pub fn display_title(&self) -> &str {
        if self.title.is_empty() {
            self.file_name()
        } else {
            &self.title
        }
    }

    /// Lowercase file extension, e.g. `epub`.
    pub fn format(&self) -> String {
        Path::new(&self.path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    pub fn status(&self) -> Option<&str> {
        self.metadata.get(STATUS_KEY).map(String::as_str)
    }
}
