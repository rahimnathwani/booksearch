//! Background indexer: walks the library, parses new or changed files and reports
//! progress to the UI over a channel.
//!
//! EPUBs are parsed in-process with `rbook`. Other formats go through Calibre's
//! `ebook-meta` when it is installed. Every parse has a timeout, and a file that hits it
//! is recorded with a status so it isn't retried on every run.

use crate::{
    book::{Book, STATUS_KEY},
    db,
};
use anyhow::Result;
use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::{Duration, UNIX_EPOCH},
};
use walkdir::WalkDir;

pub const COVER_DIR: &str = ".booksearch_covers";
pub const EXTENSIONS: [&str; 9] = [
    "epub", "azw3", "azw", "mobi", "pdf", "fb2", "lit", "lrf", "kfx",
];

const EBOOK_META: &str = "ebook-meta";
const PARSE_TIMEOUT: Duration = Duration::from_secs(60);
/// Books per transaction: small enough that results show up in the UI quickly.
const BATCH_SIZE: usize = 15;
const CHECKPOINT_EVERY_BATCHES: usize = 10;

/// Status of a non-EPUB file indexed while `ebook-meta` was missing. Unlike the timeout
/// statuses, these files are parsed again once the tool is installed.
pub const STATUS_NO_EBOOK_META: &str = "ebook-meta not found";
const STATUS_RBOOK_TIMEOUT: &str = "rbook timed out";
const STATUS_EBOOK_META_TIMEOUT: &str = "ebook-meta timed out";

#[derive(Debug)]
pub enum IndexUpdate {
    /// The walk is done and this many files need parsing.
    Total(usize),
    Book(Book),
    Removed(String),
    Progress {
        done: usize,
        total: usize,
    },
    /// A problem worth telling the user about. Printing to stderr would scribble over
    /// the TUI.
    Warning(String),
    Done,
}

pub fn spawn(root: PathBuf, tx: Sender<IndexUpdate>) {
    thread::spawn(move || {
        if let Err(e) = run(&root, &tx) {
            let _ = tx.send(IndexUpdate::Warning(format!("indexing stopped: {e:#}")));
        }
        let _ = tx.send(IndexUpdate::Done);
    });
}

/// An ebook found on disk.
struct Found {
    /// Path relative to the library root.
    rel: String,
    abs: PathBuf,
    size: u64,
    mtime: u64,
}

impl Found {
    fn is_epub(&self) -> bool {
        has_extension(&self.abs, &["epub"])
    }
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| extensions.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn scan(root: &Path) -> Vec<Found> {
    WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && has_extension(e.path(), &EXTENSIONS))
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            Some(Found {
                rel: e
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(e.path())
                    .to_string_lossy()
                    .into_owned(),
                size: md.len(),
                mtime,
                abs: e.into_path(),
            })
        })
        .collect()
}

fn run(root: &Path, tx: &Sender<IndexUpdate>) -> Result<()> {
    let conn = db::open(root)?;
    let indexed = db::indexed_files(&conn)?;
    let found = scan(root);

    let on_disk: HashSet<&str> = found.iter().map(|f| f.rel.as_str()).collect();
    for (path, old) in &indexed {
        if !on_disk.contains(path.as_str()) {
            if let Some(cover) = &old.cover {
                let _ = fs::remove_file(root.join(cover));
            }
            db::delete(&conn, path)?;
            let _ = tx.send(IndexUpdate::Removed(path.clone()));
        }
    }

    // Checked at most once, and only if a non-EPUB file needs it: starting Calibre is slow.
    let have_ebook_meta = OnceCell::new();
    let have_ebook_meta = || *have_ebook_meta.get_or_init(ebook_meta_available);

    let mut todo: Vec<Found> = found
        .into_iter()
        .filter(|f| match indexed.get(&f.rel) {
            None => true,
            Some(old) => {
                old.size != f.size
                    || old.mtime != f.mtime
                    || old.cover.as_ref().is_some_and(|c| !root.join(c).exists())
                    || (old.status.as_deref() == Some(STATUS_NO_EBOOK_META) && have_ebook_meta())
            }
        })
        .collect();
    // EPUBs first: they parse in-process and fast, the rest shell out.
    todo.sort_by_key(|f| !f.is_epub());

    let total = todo.len();
    let _ = tx.send(IndexUpdate::Total(total));
    if total == 0 {
        return Ok(());
    }

    let cover_dir = root.join(COVER_DIR);
    fs::create_dir_all(&cover_dir)?;
    let mut without_tool = 0usize;

    conn.execute_batch("BEGIN IMMEDIATE")?;
    for (i, f) in todo.into_iter().enumerate() {
        let cover_path = cover_dir.join(cover_filename(&f.rel));
        let _ = fs::remove_file(&cover_path);

        let mut book = if f.is_epub() {
            prewarm(&f.abs);
            parse_epub(&f.abs, &cover_path, &have_ebook_meta)
        } else if have_ebook_meta() {
            prewarm(&f.abs);
            parse_with_ebook_meta(&f.abs, &cover_path)
        } else {
            without_tool += 1;
            with_status(STATUS_NO_EBOOK_META)
        };
        if fs::metadata(&cover_path).is_ok_and(|m| m.len() > 0) {
            book.cover = Some(format!("{COVER_DIR}/{}", cover_filename(&f.rel)));
        }
        book.path = f.rel;
        book.size = f.size;
        book.mtime = f.mtime;

        // One bad row shouldn't abort indexing of the rest of the library.
        if let Err(e) = db::upsert(&conn, &book) {
            let _ = tx.send(IndexUpdate::Warning(format!("{}: {e:#}", book.path)));
        }
        let _ = tx.send(IndexUpdate::Book(book));
        let _ = tx.send(IndexUpdate::Progress { done: i + 1, total });

        if (i + 1) % BATCH_SIZE == 0 {
            conn.execute_batch("COMMIT")?;
            if (i + 1) % (BATCH_SIZE * CHECKPOINT_EVERY_BATCHES) == 0 {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            }
            conn.execute_batch("BEGIN IMMEDIATE")?;
        }
    }
    conn.execute_batch("COMMIT")?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");

    if without_tool > 0 {
        let books = if without_tool == 1 { "book" } else { "books" };
        let _ = tx.send(IndexUpdate::Warning(format!(
            "{EBOOK_META} (Calibre) not found: {without_tool} non-EPUB {books} listed by file name only"
        )));
    }
    Ok(())
}

fn with_status(status: &str) -> Book {
    let mut book = Book::default();
    book.metadata.insert(STATUS_KEY.into(), status.into());
    book
}

/// FNV-1a of the relative path: stable across Rust releases, unlike `DefaultHasher`.
fn cover_filename(rel: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in rel.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}.jpg")
}

/// Sequentially read the file to warm the OS page cache before parsing.
/// On spinning disks this converts the parser's later random seeks (zip central
/// directory at EOF, then back to individual entries) into RAM hits.
fn prewarm(path: &Path) {
    if let Ok(mut f) = fs::File::open(path) {
        let _ = io::copy(&mut f, &mut io::sink());
    }
}

/// Parse an EPUB in-process, falling back to `ebook-meta` if `rbook` can't read it.
fn parse_epub(path: &Path, cover_path: &Path, have_ebook_meta: &dyn Fn() -> bool) -> Book {
    let (tx, rx) = mpsc::channel();
    let (p, c) = (path.to_path_buf(), cover_path.to_path_buf());
    thread::spawn(move || {
        let _ = tx.send(read_epub(&p, &c));
    });
    match rx.recv_timeout(PARSE_TIMEOUT) {
        Ok(Some(book)) => book,
        // rbook hung and its thread is abandoned. The file is probably pathological, so
        // don't hand it to ebook-meta to hang a second time.
        Err(RecvTimeoutError::Timeout) => with_status(STATUS_RBOOK_TIMEOUT),
        // rbook rejected the file or panicked.
        Ok(None) | Err(RecvTimeoutError::Disconnected) => {
            if have_ebook_meta() {
                parse_with_ebook_meta(path, cover_path)
            } else {
                Book::default()
            }
        }
    }
}

fn read_epub(path: &Path, cover_path: &Path) -> Option<Book> {
    let epub = rbook::Epub::options()
        .skip_toc(true)
        .skip_spine(true)
        .open(path)
        .ok()?;
    let meta = epub.metadata();
    let joined = |values: Vec<&str>, sep: &str| values.join(sep);

    let title = meta
        .title()
        .map(|t| t.value().to_string())
        .unwrap_or_default();
    let author = joined(meta.creators().map(|c| c.value()).collect(), " & ");

    // Keyed the way ebook-meta prints them, so both parsers produce the same details.
    let fields = [
        ("Title", title.clone()),
        ("Author(s)", author.clone()),
        (
            "Publisher",
            joined(meta.publishers().map(|p| p.value()).collect(), ", "),
        ),
        (
            "Languages",
            meta.language()
                .map(|l| l.value().to_string())
                .unwrap_or_default(),
        ),
        (
            "Comments",
            meta.description()
                .map(|d| d.value().to_string())
                .unwrap_or_default(),
        ),
        (
            "Identifiers",
            meta.identifier()
                .map(|i| i.value().to_string())
                .unwrap_or_default(),
        ),
        (
            "Tags",
            joined(meta.tags().map(|t| t.value()).collect(), ", "),
        ),
    ];
    let metadata = fields
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.to_string(), v))
        .collect();

    if let Some(bytes) = epub
        .manifest()
        .cover_image()
        .and_then(|c| c.read_bytes().ok())
    {
        let _ = fs::write(cover_path, bytes);
    }
    Some(Book {
        title,
        author,
        metadata,
        ..Default::default()
    })
}

fn ebook_meta_available() -> bool {
    let found = Command::new(EBOOK_META)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    !matches!(found, Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn parse_with_ebook_meta(path: &Path, cover_path: &Path) -> Book {
    let mut cmd = Command::new(EBOOK_META);
    cmd.arg(path)
        .arg(format!("--get-cover={}", cover_path.display()));
    match stdout_with_timeout(cmd, PARSE_TIMEOUT) {
        Ok(Some(out)) => {
            let (title, author, metadata) = parse_ebook_meta_output(&out);
            Book {
                title,
                author,
                metadata,
                ..Default::default()
            }
        }
        // ebook-meta couldn't read the file: list it by file name.
        Ok(None) => Book::default(),
        Err(Timeout) => with_status(STATUS_EBOOK_META_TIMEOUT),
    }
}

struct Timeout;

/// Run `cmd` and return its stdout, or `None` if it failed. The child is killed if it
/// runs longer than `timeout`.
fn stdout_with_timeout(mut cmd: Command, timeout: Duration) -> Result<Option<String>, Timeout> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return Ok(None);
    };
    // Read on a thread so a chatty child can't block on a full pipe, and so the wait
    // below ends as soon as the child closes stdout rather than at the next poll.
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(timeout) {
        Ok(out) => {
            let ok = child.wait().is_ok_and(|s| s.success());
            Ok(ok.then(|| String::from_utf8_lossy(&out).into_owned()))
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(Timeout)
        }
    }
}

/// Parse `ebook-meta`'s `Key : value` lines into (title, author, all fields).
fn parse_ebook_meta_output(out: &str) -> (String, String, BTreeMap<String, String>) {
    let mut title = String::new();
    let mut author = String::new();
    let mut map = BTreeMap::new();
    for line in out.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() {
            continue;
        }
        match key.to_ascii_lowercase().as_str() {
            "title" => title = value.to_string(),
            "author(s)" | "authors" | "author" => author = value.to_string(),
            _ => {}
        }
        map.insert(key.to_string(), value.to_string());
    }
    (title, author, map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ebook_meta_output() {
        let out =
            "Title               : Dune\nAuthor(s)           : Frank Herbert [Herbert, Frank]\n\
                   Published           : 1965-08-01T00:00:00+00:00\nno colon line\n";
        let (title, author, map) = parse_ebook_meta_output(out);
        assert_eq!(title, "Dune");
        assert_eq!(author, "Frank Herbert [Herbert, Frank]");
        assert_eq!(map["Published"], "1965-08-01T00:00:00+00:00");
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn cover_filename_is_stable() {
        // Pinned values: changing the hash would orphan every cached cover.
        assert_eq!(cover_filename(""), "cbf29ce484222325.jpg");
        assert_eq!(cover_filename("sf/dune.epub"), "a6645371a96f64c9.jpg");
    }

    #[test]
    fn command_output_and_timeout() {
        let mut echo = Command::new("sh");
        echo.args(["-c", "echo hi"]);
        assert_eq!(
            stdout_with_timeout(echo, PARSE_TIMEOUT)
                .ok()
                .flatten()
                .as_deref(),
            Some("hi\n")
        );

        let mut fails = Command::new("sh");
        fails.args(["-c", "exit 3"]);
        assert!(matches!(
            stdout_with_timeout(fails, PARSE_TIMEOUT),
            Ok(None)
        ));

        let mut hangs = Command::new("sh");
        hangs.args(["-c", "sleep 30"]);
        assert!(stdout_with_timeout(hangs, Duration::from_millis(50)).is_err());
    }

    #[test]
    fn indexes_a_folder_and_notices_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("sub")).unwrap();
        // Not valid ebooks: they are indexed by file name, which is all this test needs.
        fs::write(root.join("sub/a.epub"), b"not a zip").unwrap();
        fs::write(root.join("notes.txt"), b"ignored").unwrap();

        let index = |root: &Path| -> Vec<IndexUpdate> {
            let (tx, rx) = mpsc::channel();
            run(root, &tx).unwrap();
            drop(tx);
            rx.into_iter().collect()
        };
        let books = |updates: &[IndexUpdate]| -> Vec<String> {
            updates
                .iter()
                .filter_map(|u| match u {
                    IndexUpdate::Book(b) => Some(b.path.clone()),
                    _ => None,
                })
                .collect()
        };

        assert_eq!(books(&index(root)), ["sub/a.epub"]);
        // Nothing changed: nothing is parsed again.
        let again = index(root);
        assert!(matches!(again[..], [IndexUpdate::Total(0)]), "{again:?}");

        fs::write(root.join("sub/a.epub"), b"changed size").unwrap();
        fs::write(root.join("b.EPUB"), b"x").unwrap();
        let mut changed = books(&index(root));
        changed.sort();
        assert_eq!(changed, ["b.EPUB", "sub/a.epub"]);

        fs::remove_file(root.join("sub/a.epub")).unwrap();
        let removed = index(root);
        assert!(
            matches!(&removed[..], [IndexUpdate::Removed(p), IndexUpdate::Total(0)] if p == "sub/a.epub"),
            "{removed:?}"
        );
    }
}
