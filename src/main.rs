mod probe;

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::FutureExt;
use magic_wormhole::{
    transfer,
    transit::{self, RelayHint},
    MailboxConnection, Wormhole,
};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap},
    DefaultTerminal,
};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, StatefulImage};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};
use walkdir::WalkDir;

const WORMHOLE_URL: &str = "https://github.com/magic-wormhole/magic-wormhole";

#[derive(Debug)]
enum ShareEvent {
    Code(String),
    Connected,
    Progress { sent: u64, total: u64 },
    Done,
    Error(String),
}

struct ShareHandle {
    events: Receiver<ShareEvent>,
    cancel: async_channel::Sender<()>,
    file_name: String,
}

struct ShareState {
    handle: ShareHandle,
    code: Option<String>,
    connected: bool,
    progress: Option<(u64, u64)>,
    finished: bool,
    error: Option<String>,
}

impl ShareState {
    fn new(handle: ShareHandle) -> Self {
        Self {
            handle,
            code: None,
            connected: false,
            progress: None,
            finished: false,
            error: None,
        }
    }
}

fn start_share(file: PathBuf) -> ShareHandle {
    let file_name = file
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let (event_tx, event_rx) = mpsc::channel();
    let (cancel_tx, cancel_rx) = async_channel::unbounded::<()>();
    let name_for_thread = file_name.clone();
    thread::spawn(move || {
        smol::block_on(async move {
            let tx = event_tx.clone();
            let result = run_share(file, name_for_thread, tx.clone(), cancel_rx).await;
            if let Err(e) = result {
                let _ = tx.send(ShareEvent::Error(format!("{e:#}")));
            }
            let _ = tx.send(ShareEvent::Done);
        });
    });
    ShareHandle {
        events: event_rx,
        cancel: cancel_tx,
        file_name,
    }
}

async fn run_share(
    path: PathBuf,
    file_name: String,
    tx: Sender<ShareEvent>,
    cancel_rx: async_channel::Receiver<()>,
) -> anyhow::Result<()> {
    let mailbox =
        MailboxConnection::create(transfer::APP_CONFIG, 2)
            .await
            .map_err(|e| anyhow::anyhow!("mailbox: {e}"))?;
    let _ = tx.send(ShareEvent::Code(mailbox.code().to_string()));

    let cancel_fut = {
        let rx = cancel_rx.clone();
        async move {
            let _ = rx.recv().await;
        }
    }
    .shared();

    let wormhole = futures::select! {
        w = Wormhole::connect(mailbox).fuse() => w.map_err(|e| anyhow::anyhow!("connect: {e}"))?,
        () = cancel_fut.clone().fuse() => return Ok(()),
    };
    let _ = tx.send(ShareEvent::Connected);

    let relay_hints: Vec<RelayHint> = vec![RelayHint::from_urls(
        None,
        [transit::DEFAULT_RELAY_SERVER.parse()?],
    )?];
    let abilities = transit::Abilities::ALL;

    let offer = transfer::offer::OfferSend::new_file_or_folder(file_name, path)
        .await
        .map_err(|e| anyhow::anyhow!("offer: {e}"))?;

    let progress_tx = tx.clone();
    let progress = move |sent: u64, total: u64| {
        let _ = progress_tx.send(ShareEvent::Progress { sent, total });
    };
    let transit_handler = |_info: transit::TransitInfo| {};

    transfer::send(
        wormhole,
        relay_hints,
        abilities,
        offer,
        &transit_handler,
        progress,
        cancel_fut,
    )
    .await
    .map_err(|e| anyhow::anyhow!("send: {e}"))?;
    Ok(())
}

const DB_FILE: &str = ".booksearch.db";
const COVER_DIR: &str = ".booksearch_covers";
const BATCH_SIZE: usize = 15;
const PARSE_TIMEOUT: Duration = Duration::from_secs(60);
const CHECKPOINT_EVERY_BATCHES: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct BookEntry {
    path: String,
    size: u64,
    mtime: u64,
    title: String,
    author: String,
    metadata: BTreeMap<String, String>,
    cover: Option<String>,
    /// Lowercased "filename(_→space) title author"; precomputed for fast filter matching.
    /// Not persisted — rebuilt on load and on every Book update.
    #[serde(skip)]
    search_text: String,
    /// Lowercased "title\0author"; `\0` sorts first, so this orders like (title, author).
    /// Precomputed so re-sorting during indexing doesn't allocate per comparison.
    #[serde(skip)]
    sort_key: String,
}

/// Fill the derived, non-persisted fields.
fn prepare(b: &mut BookEntry) {
    let fname = Path::new(&b.path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
        .replace('_', " ");
    b.search_text = format!("{} {} {}", fname, b.title, b.author).to_lowercase();
    b.sort_key = format!("{}\0{}", b.title, b.author).to_lowercase();
}

fn parse_terms(filter: &str) -> Vec<String> {
    filter
        .trim()
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect()
}

/// Sequentially read the file to warm the OS page cache before parsing.
/// On spinning disks this converts the parser's later random seeks (zip central
/// directory at EOF, then back to individual entries) into RAM hits.
fn prewarm_file(path: &Path) {
    use std::io::Read;
    if let Ok(mut f) = fs::File::open(path) {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match f.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

fn parse_ebook_meta(out: &str) -> (String, String, BTreeMap<String, String>) {
    let mut title = String::new();
    let mut author = String::new();
    let mut map = BTreeMap::new();
    for line in out.lines() {
        if let Some(idx) = line.find(':') {
            let (k, v) = line.split_at(idx);
            let key = k.trim().to_string();
            let val = v[1..].trim().to_string();
            if key.is_empty() {
                continue;
            }
            match key.to_ascii_lowercase().as_str() {
                "title" => title = val.clone(),
                "author(s)" | "authors" | "author" => author = val.clone(),
                _ => {}
            }
            map.insert(key, val);
        }
    }
    (title, author, map)
}

/// FNV-1a: stable across Rust releases, unlike `DefaultHasher`.
fn cover_filename(rel: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in rel.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}.jpg")
}

/// Cover paths are stored relative to the library root so moving or remounting the
/// library doesn't invalidate them. Older indexes stored absolute paths; `join` keeps
/// those working because joining an absolute path replaces the base.
fn cover_rel(rel: &str) -> String {
    format!("{COVER_DIR}/{}", cover_filename(rel))
}

fn extract_metadata_rbook(epub_path: &Path, cover_dir: &Path, rel: &str) -> Option<BookEntry> {
    use rbook::Epub;

    let epub = Epub::options()
        .skip_toc(true)
        .skip_spine(true)
        .open(epub_path)
        .ok()?;
    let meta = epub.metadata();

    let title = meta.title().map(|t| t.value().to_string()).unwrap_or_default();
    let authors: Vec<String> = meta.creators().map(|c| c.value().to_string()).collect();
    let author = authors.join(" & ");

    let mut map = BTreeMap::new();
    if !title.is_empty() {
        map.insert("Title".into(), title.clone());
    }
    if !author.is_empty() {
        map.insert("Author(s)".into(), author.clone());
    }
    let publishers: Vec<String> = meta.publishers().map(|p| p.value().to_string()).collect();
    if !publishers.is_empty() {
        map.insert("Publisher".into(), publishers.join(", "));
    }
    if let Some(lang) = meta.language() {
        map.insert("Languages".into(), lang.value().to_string());
    }
    if let Some(d) = meta.description() {
        map.insert("Comments".into(), d.value().to_string());
    }
    if let Some(id) = meta.identifier() {
        map.insert("Identifiers".into(), id.value().to_string());
    }
    let tags: Vec<String> = meta.tags().map(|t| t.value().to_string()).collect();
    if !tags.is_empty() {
        map.insert("Tags".into(), tags.join(", "));
    }

    let cover_path = cover_dir.join(cover_filename(rel));
    let _ = fs::remove_file(&cover_path);
    let cover = epub
        .manifest()
        .cover_image()
        .and_then(|c| c.read_bytes().ok())
        .filter(|b| !b.is_empty())
        .and_then(|bytes| {
            fs::write(&cover_path, &bytes).ok()?;
            Some(cover_rel(rel))
        });

    Some(BookEntry {
        path: String::new(),
        size: 0,
        mtime: 0,
        title,
        author,
        metadata: map,
        cover,
        ..Default::default()
    })
}

fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Option<std::process::Output> {
    use std::io::Read;
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = Vec::new();
                let mut err = Vec::new();
                if let Some(mut s) = child.stdout.take() {
                    let _ = s.read_to_end(&mut out);
                }
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_end(&mut err);
                }
                return Some(std::process::Output {
                    status,
                    stdout: out,
                    stderr: err,
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn extract_metadata_external(epub: &Path, cover_dir: &Path, rel: &str) -> BookEntry {
    let mut entry = BookEntry::default();
    let cover_path = cover_dir.join(cover_filename(rel));
    let _ = fs::remove_file(&cover_path);
    let cover_arg = format!("--get-cover={}", cover_path.display());
    let mut cmd = Command::new("ebook-meta");
    cmd.arg(epub).arg(&cover_arg);
    let output = run_command_with_timeout(cmd, PARSE_TIMEOUT);
    if let Some(out) = output {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).to_string();
            let (title, author, map) = parse_ebook_meta(&s);
            entry.title = title;
            entry.author = author;
            entry.metadata = map;
        }
    } else {
        entry
            .metadata
            .insert("_indexer_status".into(), "ebook-meta timed out".into());
    }
    if fs::metadata(&cover_path).map(|m| m.len() > 0).unwrap_or(false) {
        entry.cover = Some(cover_rel(rel));
    }
    entry
}

fn extract_metadata_rbook_with_timeout(
    epub_path: &Path,
    cover_dir: &Path,
    rel: &str,
) -> Result<Option<BookEntry>, ()> {
    let p = epub_path.to_path_buf();
    let cd = cover_dir.to_path_buf();
    let r = rel.to_string();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = extract_metadata_rbook(&p, &cd, &r);
        let _ = tx.send(result);
    });
    match rx.recv_timeout(PARSE_TIMEOUT) {
        Ok(v) => Ok(v),
        Err(RecvTimeoutError::Timeout) => Err(()),
        Err(RecvTimeoutError::Disconnected) => Ok(None),
    }
}

fn extract_metadata(file: &Path, cover_dir: &Path, rel: &str) -> BookEntry {
    let is_epub = file
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("epub"))
        .unwrap_or(false);
    if is_epub {
        match extract_metadata_rbook_with_timeout(file, cover_dir, rel) {
            Ok(Some(e)) => return e,
            Ok(None) => {} // rbook failed cleanly, fall back
            Err(()) => {
                // rbook hung; thread is abandoned. Mark and skip ebook-meta to avoid double hang.
                let mut entry = BookEntry::default();
                entry
                    .metadata
                    .insert("_indexer_status".into(), "rbook timed out".into());
                return entry;
            }
        }
    }
    extract_metadata_external(file, cover_dir, rel)
}

fn open_db(root: &Path) -> Result<Connection> {
    let conn = Connection::open(root.join(DB_FILE))?;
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
    )?;
    Ok(conn)
}

fn load_all_books(conn: &Connection) -> Result<Vec<BookEntry>> {
    let mut stmt = conn.prepare(
        "SELECT path,size,mtime,title,author,cover,metadata FROM books \
         ORDER BY title COLLATE NOCASE, author COLLATE NOCASE, path COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([], |r| {
        let metadata: String = r.get(6)?;
        let map: BTreeMap<String, String> = serde_json::from_str(&metadata).unwrap_or_default();
        Ok(BookEntry {
            path: r.get(0)?,
            size: r.get::<_, i64>(1)? as u64,
            mtime: r.get::<_, i64>(2)? as u64,
            title: r.get(3)?,
            author: r.get(4)?,
            cover: r.get(5)?,
            metadata: map,
            ..Default::default()
        })
    })?;
    Ok(rows
        .filter_map(Result::ok)
        .map(|mut b| {
            prepare(&mut b);
            b
        })
        .collect())
}

fn upsert_book(conn: &Connection, e: &BookEntry) -> Result<()> {
    let metadata_json = serde_json::to_string(&e.metadata)?;
    conn.prepare_cached(
        "INSERT INTO books(path,size,mtime,title,author,cover,metadata) VALUES(?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(path) DO UPDATE SET size=excluded.size,mtime=excluded.mtime,
            title=excluded.title,author=excluded.author,cover=excluded.cover,metadata=excluded.metadata",
    )?
    .execute(params![
            e.path,
            e.size as i64,
            e.mtime as i64,
            e.title,
            e.author,
            e.cover,
            metadata_json
    ])?;
    Ok(())
}

fn delete_book(conn: &Connection, path: &str) -> Result<()> {
    conn.execute("DELETE FROM books WHERE path = ?1", params![path])?;
    Ok(())
}

#[derive(Debug)]
enum IndexUpdate {
    Total(usize),
    Book(BookEntry),
    Removed(String),
    Progress { done: usize, total: usize },
    /// Non-fatal or fatal indexer problem, shown in the status bar. Printing to
    /// stderr would scribble over the TUI.
    Error(String),
    Done,
}

fn spawn_indexer(root: PathBuf, tx: Sender<IndexUpdate>) {
    thread::spawn(move || {
        if let Err(e) = run_indexer(&root, &tx) {
            let _ = tx.send(IndexUpdate::Error(format!("indexer stopped: {e:#}")));
        }
        let _ = tx.send(IndexUpdate::Done);
    });
}

fn run_indexer(root: &Path, tx: &Sender<IndexUpdate>) -> Result<()> {
    let cover_dir = root.join(COVER_DIR);
    fs::create_dir_all(&cover_dir).ok();
    let conn = open_db(root)?;

    let existing: HashMap<String, (i64, i64, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT path,size,mtime,cover FROM books")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.filter_map(Result::ok)
            .map(|(p, s, m, c)| (p, (s, m, c)))
            .collect()
    };

    let mut found: Vec<(String, u64, u64, PathBuf)> = Vec::new();
    for entry in WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        let ext_ok = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "epub" | "azw3" | "azw" | "mobi" | "pdf" | "fb2" | "lit" | "lrf" | "kfx"
                )
            })
            .unwrap_or(false);
        if !ext_ok {
            continue;
        }
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let mt = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let rel = p
            .strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .to_string();
        found.push((rel, md.len(), mt, p.to_path_buf()));
    }
    let found_keys: HashSet<String> = found.iter().map(|(r, _, _, _)| r.clone()).collect();

    for (path, (_, _, cover)) in &existing {
        if !found_keys.contains(path) {
            if let Some(c) = cover {
                let _ = fs::remove_file(root.join(c));
            }
            delete_book(&conn, path)?;
            let _ = tx.send(IndexUpdate::Removed(path.clone()));
        }
    }

    let mut to_index: Vec<(String, u64, u64, PathBuf)> = found
        .into_iter()
        .filter(|(rel, size, mt, _)| match existing.get(rel) {
            Some((s, m, c)) => {
                *s as u64 != *size
                    || *m as u64 != *mt
                    || c.as_ref().map(|p| !root.join(p).exists()).unwrap_or(false)
            }
            None => true,
        })
        .collect();

    // Index epubs first — rbook is in-process and fast; other formats shell out to ebook-meta.
    to_index.sort_by_key(|(rel, _, _, _)| {
        let is_epub = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.eq_ignore_ascii_case("epub"))
            .unwrap_or(false);
        if is_epub {
            0
        } else {
            1
        }
    });

    let total = to_index.len();
    let _ = tx.send(IndexUpdate::Total(total));
    if total == 0 {
        return Ok(());
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let mut in_batch = 0usize;
    let mut batches_since_checkpoint = 0usize;
    for (i, (rel, size, mt, path)) in to_index.into_iter().enumerate() {
        prewarm_file(&path);
        let mut e = extract_metadata(&path, &cover_dir, &rel);
        e.path = rel.clone();
        e.size = size;
        e.mtime = mt;
        // One bad row shouldn't abort indexing of the rest of the library.
        if let Err(err) = upsert_book(&conn, &e) {
            let _ = tx.send(IndexUpdate::Error(format!("{rel}: {err:#}")));
        }
        let _ = tx.send(IndexUpdate::Book(e));
        let _ = tx.send(IndexUpdate::Progress {
            done: i + 1,
            total,
        });
        in_batch += 1;
        if in_batch >= BATCH_SIZE {
            conn.execute_batch("COMMIT")?;
            batches_since_checkpoint += 1;
            if batches_since_checkpoint >= CHECKPOINT_EVERY_BATCHES {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
                batches_since_checkpoint = 0;
            }
            conn.execute_batch("BEGIN IMMEDIATE")?;
            in_batch = 0;
        }
    }
    conn.execute_batch("COMMIT")?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    Ok(())
}

/// Decoded covers are large; keep only the ones near the current selection.
const COVER_CACHE_MAX: usize = 32;

struct App {
    filter: String,
    /// Sorted by (title, author, path). Filter layers index into this.
    books: Vec<BookEntry>,
    /// path → position in `books`.
    index: HashMap<String, usize>,
    /// Stack of (filter_string, indices into `books` matching it). Bottom layer is always
    /// ("", every book). Each layer refines the one below; editing the filter pops back to
    /// the longest layer that is still a prefix. Top of stack is the current view.
    filter_stack: Vec<(String, Vec<u32>)>,
    /// Position in `filtered()`; None when the view is empty.
    selected: Option<usize>,
    /// First visible row of the book list. Only the visible window is rendered.
    list_offset: usize,
    /// Rows visible in the book list at the last draw; drives PgUp/PgDn.
    page_size: usize,
    rx: Receiver<IndexUpdate>,
    progress: Option<(usize, usize)>,
    indexing_done: bool,
    index_error: Option<String>,
    picker: Option<Picker>,
    /// Image support is still being detected.
    probing: bool,
    cover_cache: HashMap<String, Option<StatefulProtocol>>,
    share: Option<ShareState>,
    root: PathBuf,
}

impl App {
    fn new(
        books: Vec<BookEntry>,
        rx: Receiver<IndexUpdate>,
        picker: Option<Picker>,
        root: PathBuf,
    ) -> Self {
        let mut a = App {
            filter: String::new(),
            books,
            index: HashMap::new(),
            filter_stack: Vec::new(),
            selected: None,
            list_offset: 0,
            page_size: 10,
            rx,
            progress: None,
            indexing_done: false,
            index_error: None,
            picker,
            probing: false,
            cover_cache: HashMap::new(),
            share: None,
            root,
        };
        a.sort_books();
        a.rebuild_filter_stack();
        a
    }

    fn filtered(&self) -> &[u32] {
        &self.filter_stack.last().expect("base layer always present").1
    }

    fn sort_books(&mut self) {
        self.books
            .sort_by(|a, b| a.sort_key.cmp(&b.sort_key).then_with(|| a.path.cmp(&b.path)));
        self.index = self
            .books
            .iter()
            .enumerate()
            .map(|(i, b)| (b.path.clone(), i))
            .collect();
    }

    fn refine(&self, base: &[u32], terms: &[String]) -> Vec<u32> {
        if terms.is_empty() {
            return base.to_vec();
        }
        base.iter()
            .copied()
            .filter(|&i| {
                let hay = &self.books[i as usize].search_text;
                terms.iter().all(|t| hay.contains(t.as_str()))
            })
            .collect()
    }

    /// Discard the cached stack and rebuild it from `books` + the current filter.
    /// Called when book data changes, since every cached layer is then stale.
    fn rebuild_filter_stack(&mut self) {
        self.filter_stack.clear();
        let all: Vec<u32> = (0..self.books.len() as u32).collect();
        let current = if self.filter.is_empty() {
            None
        } else {
            Some(self.refine(&all, &parse_terms(&self.filter)))
        };
        self.filter_stack.push((String::new(), all));
        if let Some(v) = current {
            self.filter_stack.push((self.filter.clone(), v));
        }
        self.clamp_selection();
    }

    /// Apply a new filter string. Pops back to the longest cached layer whose filter is a
    /// prefix of `new_filter`, then refines that layer's (already narrowed) results.
    /// Refining is sound because extending a filter only adds terms or lengthens the last
    /// one, so matches can only shrink.
    fn set_filter(&mut self, new_filter: String) {
        if new_filter == self.filter {
            return;
        }
        while self.filter_stack.len() > 1
            && !new_filter.starts_with(self.filter_stack.last().unwrap().0.as_str())
        {
            self.filter_stack.pop();
        }
        let top = self.filter_stack.last().unwrap();
        if top.0 != new_filter {
            let refined = self.refine(&top.1, &parse_terms(&new_filter));
            self.filter_stack.push((new_filter.clone(), refined));
        }
        self.filter = new_filter;
        // A new query starts at the best (first) match, as in fzf.
        self.list_offset = 0;
        self.selected = if self.filtered().is_empty() { None } else { Some(0) };
    }

    fn clamp_selection(&mut self) {
        let len = self.filtered().len();
        self.selected = if len == 0 {
            None
        } else {
            Some(self.selected.unwrap_or(0).min(len - 1))
        };
    }

    fn drain_updates(&mut self) {
        let mut books_changed = false;
        let mut removed: HashSet<String> = HashSet::new();
        loop {
            match self.rx.try_recv() {
                Ok(IndexUpdate::Total(t)) => self.progress = Some((0, t)),
                Ok(IndexUpdate::Progress { done, total }) => self.progress = Some((done, total)),
                Ok(IndexUpdate::Book(mut b)) => {
                    prepare(&mut b);
                    self.cover_cache.remove(&b.path);
                    removed.remove(&b.path);
                    match self.index.get(&b.path) {
                        Some(&i) => self.books[i] = b,
                        None => {
                            self.index.insert(b.path.clone(), self.books.len());
                            self.books.push(b);
                        }
                    }
                    books_changed = true;
                }
                Ok(IndexUpdate::Removed(path)) => {
                    self.cover_cache.remove(&path);
                    removed.insert(path);
                    books_changed = true;
                }
                Ok(IndexUpdate::Error(e)) => self.index_error = Some(e),
                Ok(IndexUpdate::Done) => self.indexing_done = true,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.indexing_done = true;
                    break;
                }
            }
        }
        if books_changed {
            let prev = self.selected_book().map(|b| b.path.clone());
            if !removed.is_empty() {
                self.books.retain(|b| !removed.contains(&b.path));
            }
            self.sort_books();
            self.rebuild_filter_stack();
            // Keep the cursor on the same book as the list reshuffles under it.
            if let Some(bi) = prev.and_then(|p| self.index.get(&p).copied()) {
                if let Some(pos) = self.filtered().iter().position(|&i| i as usize == bi) {
                    self.selected = Some(pos);
                }
            }
        }
    }

    fn drain_share(&mut self) {
        let Some(state) = self.share.as_mut() else {
            return;
        };
        loop {
            match state.handle.events.try_recv() {
                Ok(ShareEvent::Code(c)) => state.code = Some(c),
                Ok(ShareEvent::Connected) => state.connected = true,
                Ok(ShareEvent::Progress { sent, total }) => {
                    state.progress = Some((sent, total))
                }
                Ok(ShareEvent::Error(e)) => {
                    state.error = Some(e);
                    state.finished = true;
                }
                Ok(ShareEvent::Done) => state.finished = true,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    state.finished = true;
                    break;
                }
            }
        }
    }

    fn start_share_for_selected(&mut self) {
        if self.share.is_some() {
            return;
        }
        let Some(book) = self.selected_book() else {
            return;
        };
        let abs = self.root.join(&book.path);
        if !abs.exists() {
            self.index_error = Some(format!("{}: file no longer exists", book.path));
            return;
        }
        let handle = start_share(abs);
        self.share = Some(ShareState::new(handle));
    }

    fn cancel_share(&mut self) {
        if let Some(state) = self.share.take() {
            let _ = state.handle.cancel.try_send(());
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.filtered().len();
        if len == 0 {
            return;
        }
        let cur = self.selected.unwrap_or(0);
        self.selected = Some(cur.saturating_add_signed(delta).min(len - 1));
    }

    fn select_edge(&mut self, last: bool) {
        let len = self.filtered().len();
        self.selected = match (len, last) {
            (0, _) => None,
            (_, false) => Some(0),
            (n, true) => Some(n - 1),
        };
    }

    fn selected_book(&self) -> Option<&BookEntry> {
        let i = *self.filtered().get(self.selected?)?;
        self.books.get(i as usize)
    }

    fn current_cover_protocol(&mut self) -> Option<&mut StatefulProtocol> {
        let path = self.selected_book()?.path.clone();
        if !self.cover_cache.contains_key(&path) {
            if self.cover_cache.len() >= COVER_CACHE_MAX {
                self.cover_cache.clear();
            }
            let proto = self.load_cover(&path);
            self.cover_cache.insert(path.clone(), proto);
        }
        self.cover_cache.get_mut(&path).and_then(|o| o.as_mut())
    }

    fn load_cover(&self, path: &str) -> Option<StatefulProtocol> {
        let picker = self.picker.as_ref()?;
        let book = &self.books[*self.index.get(path)?];
        let cover_path = self.root.join(book.cover.as_ref()?);
        let img = image::ImageReader::open(cover_path)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?;
        Some(picker.new_resize_protocol(img))
    }
}

fn run_tui(initial: Vec<BookEntry>, rx: Receiver<IndexUpdate>, root: PathBuf) -> Result<()> {
    // Also installs a panic hook that restores the terminal before the panic prints.
    // Mouse capture stays off so the wormhole code can be selected and copied.
    let mut terminal = ratatui::try_init()?;
    let mut app = App::new(initial, rx, None, root);
    let res = match probe_terminal(&mut terminal, &mut app) {
        Ok(true) => Ok(()),
        Ok(false) => event_loop(&mut terminal, &mut app),
        Err(e) => Err(e),
    };
    app.cancel_share();
    ratatui::restore();
    res
}

fn apply_keys(app: &mut App, keys: Vec<KeyEvent>) -> bool {
    keys.into_iter().any(|k| handle_key(app, k))
}

/// Detect image support with the UI already up. Keys typed before or during detection
/// (including while the index loaded) are applied as they arrive instead of being
/// swallowed. Returns true if one of them quit the app.
#[cfg(unix)]
fn probe_terminal(terminal: &mut DefaultTerminal, app: &mut App) -> Result<bool> {
    use std::io::{IsTerminal, Write};

    if !std::io::stdin().is_terminal() {
        app.picker = Some(Picker::halfblocks());
        return Ok(false);
    }
    app.probing = true;
    terminal.draw(|f| draw(f, app))?;

    let tmux = probe::in_tmux();
    if tmux {
        // Replies only make it back through tmux with passthrough on.
        let _ = Command::new("tmux")
            .args(["set", "-p", "allow-passthrough", "on"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let mut out = std::io::stdout();
    out.write_all(probe::query(tmux).as_bytes())?;
    out.flush()?;

    let mut p = probe::Probe::default();
    let mut pending = Vec::new();
    let mut quit = false;
    let deadline = Instant::now() + probe::PROBE_TIMEOUT;
    // Even after a quit key, wait for the replies: leaving earlier would dump them
    // into the shell prompt.
    while !p.done {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Some(bytes) = probe::read_stdin(left.min(Duration::from_millis(150)))? {
            pending.extend(p.feed(&bytes));
        }
        let keys = probe::decode_keys(&mut pending, false);
        if !quit {
            quit = apply_keys(app, keys);
            app.drain_updates();
            app.drain_share();
            terminal.draw(|f| draw(f, app))?;
        }
    }
    pending.extend(p.finish());
    let keys = probe::decode_keys(&mut pending, true);
    quit = quit || apply_keys(app, keys);
    app.picker = Some(p.picker());
    app.probing = false;
    Ok(quit)
}

#[cfg(not(unix))]
fn probe_terminal(_terminal: &mut DefaultTerminal, app: &mut App) -> Result<bool> {
    app.picker = Picker::from_query_stdio().ok();
    Ok(false)
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    loop {
        app.drain_updates();
        app.drain_share();
        terminal.draw(|f| draw(f, app))?;
        if !event::poll(Duration::from_millis(150))? {
            continue;
        }
        // Handle everything already queued before redrawing, so fast typing or a
        // paste costs one redraw instead of one per character.
        loop {
            if let Event::Key(key) = event::read()? {
                if handle_key(app, key) {
                    return Ok(());
                }
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

/// Returns true when the app should quit.
fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
        return false;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        return true;
    }
    if app.share.is_some() {
        if key.code == KeyCode::Esc {
            app.cancel_share();
        }
        return false;
    }
    match key.code {
        KeyCode::Esc => return true,
        KeyCode::Enter => app.start_share_for_selected(),
        KeyCode::Up => app.move_selection(-1),
        KeyCode::Down => app.move_selection(1),
        KeyCode::Char('p') if ctrl => app.move_selection(-1),
        KeyCode::Char('n') if ctrl => app.move_selection(1),
        KeyCode::PageUp => app.move_selection(-(app.page_size as isize)),
        KeyCode::PageDown => app.move_selection(app.page_size as isize),
        KeyCode::Home => app.select_edge(false),
        KeyCode::End => app.select_edge(true),
        KeyCode::Char('u') if ctrl => app.set_filter(String::new()),
        KeyCode::Char('w') if ctrl => {
            let trimmed = app.filter.trim_end();
            let cut = trimmed.rfind(char::is_whitespace).map_or(0, |i| i + 1);
            let new = app.filter[..cut].to_string();
            app.set_filter(new);
        }
        KeyCode::Backspace => {
            let mut new = app.filter.clone();
            new.pop();
            app.set_filter(new);
        }
        KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            let mut new = app.filter.clone();
            new.push(c);
            app.set_filter(new);
        }
        _ => {}
    }
    false
}

fn book_label(b: &BookEntry) -> String {
    match (b.title.is_empty(), b.author.is_empty()) {
        (false, false) => format!("{} — {}", b.title, b.author),
        (false, true) => b.title.clone(),
        (true, _) => Path::new(&b.path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| b.path.clone()),
    }
}

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1), Constraint::Length(1)])
        .split(f.area());

    let filter_text = format!("{}_", app.filter);
    let match_count = app.filtered().len();
    let title = match (app.progress, app.indexing_done) {
        (_, true) => format!(
            "Filter ({} matches, {} books)",
            match_count,
            app.books.len()
        ),
        (Some((d, t)), false) if t > 0 => {
            format!("Filter ({} matches, indexing {}/{})", match_count, d, t)
        }
        _ => format!("Filter ({} matches, scanning...)", match_count),
    };
    let filter = Paragraph::new(filter_text)
        .block(Block::default().borders(Borders::ALL).title(title));
    f.render_widget(filter, chunks[0]);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(chunks[1]);

    // Scroll so the selection stays visible, then build items for the visible window
    // only: formatting every match each frame is what made large libraries sluggish.
    let height = body[0].height.saturating_sub(2) as usize;
    app.page_size = height.max(1);
    app.list_offset = app.list_offset.min(match_count.saturating_sub(height));
    if let Some(sel) = app.selected {
        if sel < app.list_offset {
            app.list_offset = sel;
        } else if height > 0 && sel >= app.list_offset + height {
            app.list_offset = sel + 1 - height;
        }
    }
    let end = (app.list_offset + height).min(match_count);
    let items: Vec<ListItem> = app.filtered()[app.list_offset..end]
        .iter()
        .map(|&i| ListItem::new(Line::from(book_label(&app.books[i as usize]))))
        .collect();
    let list_title = match app.selected {
        Some(s) => format!("Books ({}/{})", s + 1, match_count),
        None => "Books".into(),
    };
    let mut list_state =
        ListState::default().with_selected(app.selected.map(|s| s - app.list_offset));
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(list_title))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▶ ");
    f.render_stateful_widget(list, body[0], &mut list_state);

    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(45), Constraint::Min(1)])
        .split(body[1]);

    let cover_block = Block::default().borders(Borders::ALL).title("Cover");
    let cover_inner = cover_block.inner(right[0]);
    f.render_widget(cover_block, right[0]);
    if let Some(proto) = app.current_cover_protocol() {
        let img = StatefulImage::<StatefulProtocol>::default();
        f.render_stateful_widget(img, cover_inner, proto);
    } else {
        let msg = if app.probing {
            "(checking terminal…)"
        } else if app.picker.is_none() {
            "(terminal does not support images)"
        } else {
            "(no cover)"
        };
        f.render_widget(Paragraph::new(msg), cover_inner);
    }

    let bold = Style::default().add_modifier(Modifier::BOLD);
    let detail_lines: Vec<Line> = match app.selected_book() {
        Some(b) => {
            let mut lines = vec![
                Line::from(vec![Span::styled("Title:  ", bold), Span::raw(b.title.clone())]),
                Line::from(vec![Span::styled("Author: ", bold), Span::raw(b.author.clone())]),
                Line::from(vec![Span::styled("File:   ", bold), Span::raw(b.path.clone())]),
                Line::from(vec![
                    Span::styled("Size:   ", bold),
                    Span::raw(human_bytes(b.size)),
                ]),
                Line::from(""),
            ];
            for (k, v) in &b.metadata {
                let kl = k.to_ascii_lowercase();
                if matches!(kl.as_str(), "title" | "author(s)" | "authors" | "author")
                    || kl.starts_with('_')
                {
                    continue;
                }
                lines.push(Line::from(vec![
                    Span::styled(format!("{}: ", k), bold),
                    Span::raw(v.clone()),
                ]));
            }
            if let Some(status) = b.metadata.get("_indexer_status") {
                lines.push(Line::from(Span::styled(
                    format!("Indexer: {status}"),
                    Style::default().fg(Color::Yellow),
                )));
            }
            lines
        }
        None => vec![Line::from("No selection")],
    };
    let details = Paragraph::new(detail_lines)
        .block(Block::default().borders(Borders::ALL).title("Details"))
        .wrap(Wrap { trim: false });
    f.render_widget(details, right[1]);

    let status = match &app.index_error {
        Some(e) => Paragraph::new(e.as_str()).style(Style::default().fg(Color::Red)),
        None => Paragraph::new(
            "Type to filter · ↑↓ PgUp PgDn move · Ctrl-W del word · Ctrl-U clear · Enter share · Esc quit",
        ),
    };
    f.render_widget(status, chunks[2]);

    if app.share.is_some() {
        draw_share_modal(f, app);
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

fn draw_share_modal(f: &mut ratatui::Frame, app: &App) {
    let Some(state) = app.share.as_ref() else {
        return;
    };
    let area = centered_rect(70, 30, f.area());
    f.render_widget(Clear, area);
    let title = if state.finished {
        if state.error.is_some() {
            "Share — error (Esc to close)"
        } else {
            "Share — done (Esc to close)"
        }
    } else {
        "Sharing via magic-wormhole (Esc to cancel)"
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .style(Style::default());
    let inner = block.inner(area);
    f.render_widget(block, area);

    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let file_line = Paragraph::new(Line::from(vec![
        Span::styled("File: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(state.handle.file_name.clone()),
    ]));
    f.render_widget(file_line, layout[0]);

    let code_text = match &state.code {
        Some(c) => c.clone(),
        None => "(allocating…)".into(),
    };
    let code_line = Paragraph::new(vec![
        Line::from(Span::styled(
            "Code:",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            code_text,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
    ]);
    f.render_widget(code_line, layout[1]);

    let info_lines = vec![
        Line::from(vec![
            Span::styled("Recipient: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("install magic-wormhole and run:"),
        ]),
        Line::from(Span::raw(format!(
            "  wormhole receive {}",
            state.code.clone().unwrap_or_default()
        ))),
    ];
    f.render_widget(Paragraph::new(info_lines), layout[2]);

    let url_line = Paragraph::new(Line::from(vec![
        Span::styled("Get it: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(WORMHOLE_URL),
    ]));
    f.render_widget(url_line, layout[3]);

    let status = if let Some(e) = &state.error {
        format!("Error: {}", e)
    } else if state.finished {
        "Transfer complete.".into()
    } else if let Some((sent, total)) = state.progress {
        format!("Transferring: {} / {}", human_bytes(sent), human_bytes(total))
    } else if state.connected {
        "Peer connected; negotiating transit…".into()
    } else {
        "Waiting for receiver…".into()
    };
    f.render_widget(Paragraph::new(status), layout[4]);

    if let Some((sent, total)) = state.progress {
        if total > 0 {
            let ratio = (sent as f64 / total as f64).clamp(0.0, 1.0);
            let gauge = Gauge::default()
                .block(Block::default())
                .gauge_style(Style::default().fg(Color::Green))
                .ratio(ratio);
            f.render_widget(gauge, layout[5]);
        }
    } else if let Some(code) = &state.code {
        if let Some(qr) = render_qr(&format!("wormhole-transfer:{code}")) {
            f.render_widget(
                Paragraph::new(qr)
                    .alignment(Alignment::Center)
                    .style(Style::default().fg(Color::Black).bg(Color::White)),
                layout[5],
            );
        }
    }
}

fn render_qr(data: &str) -> Option<String> {
    use qrcode::render::unicode;
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let qr = code
        .render::<unicode::Dense1x2>()
        .quiet_zone(true)
        .build();
    // Wrap with a 1-cell padding so the white background extends one block
    // around the QR. Caller paints fg=Black bg=White, giving the conventional
    // printed-on-paper appearance that scanners expect.
    let width = qr.lines().next().map(|l| l.chars().count()).unwrap_or(0);
    let pad_line: String = " ".repeat(width + 2);
    let mut out = String::with_capacity(qr.len() + width * 4 + 8);
    out.push_str(&pad_line);
    out.push('\n');
    for line in qr.lines() {
        out.push(' ');
        out.push_str(line);
        out.push(' ');
        out.push('\n');
    }
    out.push_str(&pad_line);
    Some(out)
}

fn main() -> Result<()> {
    let cwd = std::env::current_dir().context("getting cwd")?;
    let conn = open_db(&cwd)?;
    let initial = load_all_books(&conn)?;
    drop(conn);

    let (tx, rx) = mpsc::channel();
    spawn_indexer(cwd.clone(), tx);

    run_tui(initial, rx, cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(path: &str, title: &str, author: &str) -> BookEntry {
        BookEntry {
            path: path.into(),
            title: title.into(),
            author: author.into(),
            ..Default::default()
        }
    }

    fn app(books: Vec<BookEntry>) -> (App, Sender<IndexUpdate>) {
        let (tx, rx) = mpsc::channel();
        let books = books
            .into_iter()
            .map(|mut b| {
                prepare(&mut b);
                b
            })
            .collect();
        (App::new(books, rx, None, PathBuf::from("/lib")), tx)
    }

    fn library() -> Vec<BookEntry> {
        vec![
            book("sf/dune.epub", "Dune", "Frank Herbert"),
            book("sf/children_of_dune.epub", "Children of Dune", "Frank Herbert"),
            book("sf/hyperion.epub", "Hyperion", "Dan Simmons"),
            book("misc/untitled_scan.pdf", "", ""),
            book("lit/emma.mobi", "Emma", "Jane Austen"),
        ]
    }

    fn titles(a: &App) -> Vec<String> {
        a.filtered()
            .iter()
            .map(|&i| book_label(&a.books[i as usize]))
            .collect()
    }

    /// Ground truth: filter from scratch, no stack.
    fn brute(a: &App, filter: &str) -> Vec<String> {
        let terms = parse_terms(filter);
        a.books
            .iter()
            .filter(|b| terms.iter().all(|t| b.search_text.contains(t.as_str())))
            .map(book_label)
            .collect()
    }

    #[test]
    fn sorted_by_title_then_author_untitled_first() {
        let (a, _tx) = app(library());
        assert_eq!(
            titles(&a),
            [
                "untitled_scan.pdf",
                "Children of Dune — Frank Herbert",
                "Dune — Frank Herbert",
                "Emma — Jane Austen",
                "Hyperion — Dan Simmons",
            ]
        );
    }

    #[test]
    fn incremental_filter_matches_brute_force_through_edits() {
        let (mut a, _tx) = app(library());
        // Type, backspace, retype, replace, clear: every step must equal a fresh filter.
        let steps = [
            "d", "du", "dun", "dune", "dune ", "dune h", "dune he", "dune h", "dune ", "dune c",
            "dune", "fr", "frank", "frank s", "", "UNTITLED", "untitled scan", "zzz", "a",
            "dan", "jane austen", "jane", "",
        ];
        for s in steps {
            a.set_filter(s.to_string());
            assert_eq!(titles(&a), brute(&a, s), "filter {s:?}");
        }
    }

    #[test]
    fn filename_underscores_match_as_spaces() {
        let (mut a, _tx) = app(library());
        a.set_filter("children of".into());
        assert_eq!(titles(&a), ["Children of Dune — Frank Herbert"]);
        a.set_filter("untitled scan".into());
        assert_eq!(titles(&a), ["untitled_scan.pdf"]);
    }

    #[test]
    fn new_filter_resets_selection_to_top() {
        let (mut a, _tx) = app(library());
        a.select_edge(true);
        assert_eq!(a.selected, Some(4));
        a.set_filter("e".into());
        assert_eq!(a.selected, Some(0));
        a.set_filter("zzz".into());
        assert_eq!(a.selected, None);
        a.move_selection(1); // no panic on empty view
    }

    #[test]
    fn index_updates_keep_cursor_on_same_book() {
        let (mut a, tx) = app(library());
        a.set_filter("herbert".into());
        a.move_selection(1);
        assert_eq!(a.selected_book().unwrap().title, "Dune");
        // A new book sorting before the selection, plus a removal, shifts positions.
        tx.send(IndexUpdate::Book(book("sf/chapterhouse.epub", "Chapterhouse: Dune", "Frank Herbert")))
            .unwrap();
        tx.send(IndexUpdate::Removed("lit/emma.mobi".into())).unwrap();
        a.drain_updates();
        assert_eq!(a.books.len(), 5);
        assert_eq!(a.filtered().len(), 3);
        assert_eq!(a.selected_book().unwrap().title, "Dune");
        assert_eq!(a.index.len(), a.books.len());
        for (i, b) in a.books.iter().enumerate() {
            assert_eq!(a.index[&b.path], i);
        }
    }

    #[test]
    fn updated_book_is_replaced_not_duplicated() {
        let (mut a, tx) = app(library());
        tx.send(IndexUpdate::Book(book("misc/untitled_scan.pdf", "Field Notes", "Anon")))
            .unwrap();
        a.drain_updates();
        assert_eq!(a.books.len(), 5);
        a.set_filter("field".into());
        assert_eq!(titles(&a), ["Field Notes — Anon"]);
    }

    #[test]
    fn ctrl_w_deletes_last_word() {
        let (mut a, _tx) = app(library());
        let ctrl_w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        a.set_filter("frank herbert  ".into());
        handle_key(&mut a, ctrl_w);
        assert_eq!(a.filter, "frank ");
        handle_key(&mut a, ctrl_w);
        assert_eq!(a.filter, "");
    }

    #[test]
    fn ctrl_chars_are_not_typed_into_filter() {
        let (mut a, _tx) = app(library());
        handle_key(&mut a, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        handle_key(&mut a, KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
        assert_eq!(a.filter, "D");
        assert!(handle_key(&mut a, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    }

    #[test]
    fn parses_ebook_meta_output() {
        let out = "Title               : Dune\nAuthor(s)           : Frank Herbert [Herbert, Frank]\n\
                   Published           : 1965-08-01T00:00:00+00:00\nno colon line\n";
        let (title, author, map) = parse_ebook_meta(out);
        assert_eq!(title, "Dune");
        assert_eq!(author, "Frank Herbert [Herbert, Frank]");
        assert_eq!(map["Published"], "1965-08-01T00:00:00+00:00");
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn cover_filename_is_stable() {
        // Pinned value: changing the hash would orphan every cached cover.
        assert_eq!(cover_filename("sf/dune.epub"), cover_filename("sf/dune.epub"));
        assert_eq!(cover_filename(""), "cbf29ce484222325.jpg");
        assert_eq!(cover_rel("x"), format!("{COVER_DIR}/{}", cover_filename("x")));
    }

    #[test]
    fn human_readable_sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
    }
}
