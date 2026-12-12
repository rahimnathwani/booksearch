//! The sidecar SQLite index: one row per book, keyed by path relative to the library.

use crate::book::{Book, STATUS_KEY};
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::{collections::HashMap, path::Path};

pub const DB_FILE: &str = ".booksearch.db";

pub fn open(root: &Path) -> Result<Connection> {
    let path = root.join(DB_FILE);
    let conn = Connection::open(&path)
        .with_context(|| format!("opening the index at {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", -65536i64)?; // 64 MB
    conn.pragma_update(None, "mmap_size", 268435456i64)?; // 256 MB
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS books (
            path TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            author TEXT NOT NULL DEFAULT '',
            cover TEXT,
            metadata TEXT NOT NULL DEFAULT '{}'
         );
         -- Older versions kept an FTS5 mirror that was never queried and whose
         -- per-row DELETE scanned the whole table.
         DROP TABLE IF EXISTS books_fts;",
    )
    .with_context(|| format!("preparing the index at {}", path.display()))?;
    Ok(conn)
}

pub fn load_all(conn: &Connection) -> Result<Vec<Book>> {
    let mut stmt = conn.prepare("SELECT path,size,mtime,title,author,cover,metadata FROM books")?;
    let rows = stmt.query_map([], |r| {
        let metadata: String = r.get(6)?;
        Ok(Book {
            path: r.get(0)?,
            size: r.get::<_, i64>(1)? as u64,
            mtime: r.get::<_, i64>(2)? as u64,
            title: r.get(3)?,
            author: r.get(4)?,
            cover: r.get(5)?,
            // A row with unreadable metadata is still worth listing.
            metadata: serde_json::from_str(&metadata).unwrap_or_default(),
            ..Default::default()
        })
    })?;
    rows.collect::<rusqlite::Result<_>>()
        .context("reading the index")
}

/// What the indexer needs to decide whether a file must be parsed again.
pub struct Indexed {
    pub size: u64,
    pub mtime: u64,
    pub cover: Option<String>,
    pub status: Option<String>,
}

pub fn indexed_files(conn: &Connection) -> Result<HashMap<String, Indexed>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT path,size,mtime,cover,
                CASE WHEN json_valid(metadata) THEN json_extract(metadata,'$.{STATUS_KEY}') END
         FROM books"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            Indexed {
                size: r.get::<_, i64>(1)? as u64,
                mtime: r.get::<_, i64>(2)? as u64,
                cover: r.get(3)?,
                status: r.get(4)?,
            },
        ))
    })?;
    rows.collect::<rusqlite::Result<_>>()
        .context("reading the index")
}

pub fn upsert(conn: &Connection, b: &Book) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO books(path,size,mtime,title,author,cover,metadata) VALUES(?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(path) DO UPDATE SET size=excluded.size,mtime=excluded.mtime,
            title=excluded.title,author=excluded.author,cover=excluded.cover,metadata=excluded.metadata",
    )?
    .execute(params![
        b.path,
        b.size as i64,
        b.mtime as i64,
        b.title,
        b.author,
        b.cover,
        serde_json::to_string(&b.metadata)?
    ])?;
    Ok(())
}

pub fn delete(conn: &Connection, path: &str) -> Result<()> {
    conn.execute("DELETE FROM books WHERE path = ?1", params![path])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_books_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(dir.path()).unwrap();
        let mut book = Book {
            path: "sf/dune.epub".into(),
            size: 42,
            mtime: 7,
            title: "Dune".into(),
            author: "Frank Herbert".into(),
            cover: Some("covers/x.jpg".into()),
            ..Default::default()
        };
        book.metadata.insert("Publisher".into(), "Ace".into());
        upsert(&conn, &book).unwrap();

        // Upserting the same path replaces the row.
        book.size = 43;
        book.metadata
            .insert(STATUS_KEY.into(), "rbook timed out".into());
        upsert(&conn, &book).unwrap();

        let loaded = load_all(&conn).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "Dune");
        assert_eq!(loaded[0].size, 43);
        assert_eq!(loaded[0].metadata["Publisher"], "Ace");

        let files = indexed_files(&conn).unwrap();
        let f = &files["sf/dune.epub"];
        assert_eq!((f.size, f.mtime), (43, 7));
        assert_eq!(f.cover.as_deref(), Some("covers/x.jpg"));
        assert_eq!(f.status.as_deref(), Some("rbook timed out"));

        delete(&conn, "sf/dune.epub").unwrap();
        assert!(load_all(&conn).unwrap().is_empty());
    }
}
