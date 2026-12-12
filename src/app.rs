//! Application state and key handling. Drawing lives in `ui`.

use crate::{book::Book, indexer::IndexUpdate, search::Query, share::Share};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc::{Receiver, TryRecvError},
};

/// Decoded covers are large; keep only the ones near the current selection.
const COVER_CACHE_MAX: usize = 32;

/// The filter line: text plus a cursor, with the usual readline-style edits.
#[derive(Debug, Default)]
pub struct Input {
    text: String,
    /// Byte offset into `text`, always on a char boundary.
    cursor: usize,
}

impl Input {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn before_cursor(&self) -> &str {
        &self.text[..self.cursor]
    }

    fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn prev_boundary(&self) -> usize {
        self.before_cursor()
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    fn left(&mut self) {
        self.cursor = self.prev_boundary();
    }

    fn right(&mut self) {
        self.cursor = self.next_boundary();
    }

    fn backspace(&mut self) {
        let start = self.prev_boundary();
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    fn delete(&mut self) {
        self.text.drain(self.cursor..self.next_boundary());
    }

    /// Delete the word before the cursor, and any whitespace between it and the cursor.
    fn delete_word(&mut self) {
        let before = self.before_cursor().trim_end();
        let start = before.rfind(char::is_whitespace).map_or(0, |i| i + 1);
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    fn delete_to_start(&mut self) {
        self.text.drain(..self.cursor);
        self.cursor = 0;
    }

    fn delete_to_end(&mut self) {
        self.text.truncate(self.cursor);
    }
}

pub enum Indexing {
    /// Walking the library to find what changed.
    Scanning,
    Parsing {
        done: usize,
        total: usize,
    },
    Done,
}

pub struct Notice {
    pub text: String,
    pub is_error: bool,
}

/// One cached filter result.
struct Layer {
    filter: String,
    /// Indices into `App::books`, best match first.
    matches: Vec<u32>,
}

pub struct App {
    pub root: PathBuf,
    /// Sorted by title, author, path. Layers index into this.
    books: Vec<Book>,
    /// Path to position in `books`.
    by_path: HashMap<String, usize>,
    pub input: Input,
    /// The parsed form of `input`, kept for highlighting matches.
    pub query: Query,
    /// Cached results for prefixes of the current filter. The bottom layer is always
    /// ("", every book) and the top is the current view. Each layer was computed from
    /// the one below, so typing only searches the previous result, and deleting pops back
    /// to a result that is already there.
    layers: Vec<Layer>,
    /// Position in `matches()`; `None` when there are no matches.
    pub selected: Option<usize>,
    /// First visible row of the list. Set by `ui` so the selection stays on screen.
    pub list_offset: usize,
    /// Rows visible in the list at the last draw; drives PgUp/PgDn.
    pub page_size: usize,
    updates: Receiver<IndexUpdate>,
    pub indexing: Indexing,
    /// Shown in the footer until the next key press.
    pub notice: Option<Notice>,
    pub share: Option<Share>,
    /// How to draw images. `None` while the terminal is still being probed.
    pub picker: Option<Picker>,
    cover_cache: HashMap<String, Option<StatefulProtocol>>,
}

impl App {
    pub fn new(mut books: Vec<Book>, updates: Receiver<IndexUpdate>, root: PathBuf) -> Self {
        books.iter_mut().for_each(Book::prepare);
        let mut app = App {
            root,
            books,
            by_path: HashMap::new(),
            input: Input::default(),
            query: Query::default(),
            layers: Vec::new(),
            selected: None,
            list_offset: 0,
            page_size: 10,
            updates,
            indexing: Indexing::Scanning,
            notice: None,
            share: None,
            picker: None,
            cover_cache: HashMap::new(),
        };
        app.books_changed();
        app
    }

    pub fn book_count(&self) -> usize {
        self.books.len()
    }

    /// Indices of the books matching the current filter, best match first.
    pub fn matches(&self) -> &[u32] {
        &self
            .layers
            .last()
            .expect("base layer always present")
            .matches
    }

    pub fn book(&self, index: u32) -> &Book {
        &self.books[index as usize]
    }

    pub fn selected_book(&self) -> Option<&Book> {
        let i = *self.matches().get(self.selected?)?;
        self.books.get(i as usize)
    }

    /// True while a background thread may still send something to draw.
    pub fn is_busy(&self) -> bool {
        !matches!(self.indexing, Indexing::Done)
            || self.share.as_ref().is_some_and(|s| !s.finished())
    }

    /// Books matching `query` among `base`, ordered by rank and then by library order.
    fn search(&self, base: &[u32], query: &Query) -> Vec<u32> {
        if query.is_empty() {
            return base.to_vec();
        }
        let mut ranked: Vec<(u32, u32)> = base
            .iter()
            .filter_map(|&i| Some((query.rank(&self.books[i as usize].haystack)?, i)))
            .collect();
        ranked.sort_unstable();
        ranked.into_iter().map(|(_, i)| i).collect()
    }

    /// Re-sort after `books` changed and rebuild the layers, which all index into it.
    fn books_changed(&mut self) {
        self.books.sort_by(|a, b| {
            a.haystack
                .sort_key()
                .cmp(b.haystack.sort_key())
                .then_with(|| a.path.cmp(&b.path))
        });
        self.by_path = self
            .books
            .iter()
            .enumerate()
            .map(|(i, b)| (b.path.clone(), i))
            .collect();

        let all: Vec<u32> = (0..self.books.len() as u32).collect();
        let filter = self.input.text().to_string();
        let current = (!filter.is_empty()).then(|| Layer {
            matches: self.search(&all, &self.query),
            filter,
        });
        self.layers.clear();
        self.layers.push(Layer {
            filter: String::new(),
            matches: all,
        });
        self.layers.extend(current);

        let len = self.matches().len();
        self.selected = (len > 0).then(|| self.selected.unwrap_or(0).min(len - 1));
    }

    /// Bring the view in line with the filter text after an edit.
    ///
    /// Pops back to the longest cached layer whose filter is a prefix of the new one, then
    /// searches within that layer's matches. That is sound because extending a filter only
    /// adds terms or lengthens the last one, so the matches can only shrink.
    fn filter_changed(&mut self) {
        let filter = self.input.text();
        let is_prefix = |l: &Layer| filter.starts_with(&l.filter);
        if self.layers.last().is_some_and(|l| l.filter == filter) {
            return; // Only the cursor moved.
        }
        while self.layers.len() > 1 && !self.layers.last().is_some_and(is_prefix) {
            self.layers.pop();
        }
        self.query = Query::parse(filter);
        let top = self.layers.last().expect("base layer always present");
        if top.filter != filter {
            let layer = Layer {
                filter: filter.to_string(),
                matches: self.search(&top.matches, &self.query),
            };
            self.layers.push(layer);
        }
        // A new query starts at the best match, as in fzf.
        self.list_offset = 0;
        self.selected = (!self.matches().is_empty()).then_some(0);
    }

    fn edit(&mut self, edit: impl FnOnce(&mut Input)) {
        edit(&mut self.input);
        self.filter_changed();
    }

    #[cfg(test)]
    pub fn set_filter(&mut self, filter: &str) {
        self.edit(|i| {
            i.text = filter.to_string();
            i.cursor = filter.len();
        });
    }

    /// Apply what the indexer and an active share have reported since the last call.
    /// Returns true if there is something new to draw.
    pub fn poll_background(&mut self) -> bool {
        let shared = self.share.as_mut().is_some_and(Share::poll);
        self.drain_index_updates() || shared
    }

    fn drain_index_updates(&mut self) -> bool {
        let mut changed = false;
        let mut books_changed = false;
        let mut removed: HashSet<String> = HashSet::new();
        loop {
            match self.updates.try_recv() {
                Ok(IndexUpdate::Total(total)) => {
                    self.indexing = Indexing::Parsing { done: 0, total };
                }
                Ok(IndexUpdate::Progress { done, total }) => {
                    self.indexing = Indexing::Parsing { done, total };
                }
                Ok(IndexUpdate::Book(mut book)) => {
                    book.prepare();
                    self.cover_cache.remove(&book.path);
                    removed.remove(&book.path);
                    match self.by_path.get(&book.path) {
                        Some(&i) => self.books[i] = book,
                        None => {
                            self.by_path.insert(book.path.clone(), self.books.len());
                            self.books.push(book);
                        }
                    }
                    books_changed = true;
                }
                Ok(IndexUpdate::Removed(path)) => {
                    self.cover_cache.remove(&path);
                    removed.insert(path);
                    books_changed = true;
                }
                Ok(IndexUpdate::Warning(text)) => {
                    self.notice = Some(Notice {
                        text,
                        is_error: true,
                    });
                }
                Ok(IndexUpdate::Done) | Err(TryRecvError::Disconnected) => {
                    if matches!(self.indexing, Indexing::Done) {
                        break;
                    }
                    self.indexing = Indexing::Done;
                }
                Err(TryRecvError::Empty) => break,
            }
            changed = true;
        }
        if books_changed {
            let selected_path = self.selected_book().map(|b| b.path.clone());
            self.books.retain(|b| !removed.contains(&b.path));
            self.books_changed();
            // Keep the cursor on the same book as the list reshuffles under it.
            let position = selected_path
                .and_then(|p| self.by_path.get(&p))
                .and_then(|&i| self.matches().iter().position(|&m| m as usize == i));
            if position.is_some() {
                self.selected = position;
            }
        }
        changed
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.matches().len();
        if let Some(cur) = self.selected {
            self.selected = Some(cur.saturating_add_signed(delta).min(len - 1));
        }
    }

    fn select_edge(&mut self, last: bool) {
        let len = self.matches().len();
        self.selected = (len > 0).then(|| if last { len - 1 } else { 0 });
    }

    fn selected_file(&mut self) -> Option<PathBuf> {
        let book = self.selected_book()?;
        let file = self.root.join(&book.path);
        if file.exists() {
            return Some(file);
        }
        let text = format!("{} is no longer there", book.path);
        self.notice = Some(Notice {
            text,
            is_error: true,
        });
        None
    }

    fn share_selected(&mut self) {
        if let Some(file) = self.selected_file() {
            self.share = Some(Share::start(file));
        }
    }

    fn open_selected(&mut self) {
        let Some(file) = self.selected_file() else {
            return;
        };
        let name = file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.notice = Some(match open_with_default_app(&file) {
            Ok(()) => Notice {
                text: format!("Opened {name}"),
                is_error: false,
            },
            Err(e) => Notice {
                text: format!("Could not open {name}: {e}"),
                is_error: true,
            },
        });
    }

    /// Text pasted into the terminal. Line breaks become spaces so a pasted title with a
    /// trailing newline doesn't act as Enter.
    pub fn handle_paste(&mut self, text: &str) {
        if self.share.is_none() {
            let text: String = text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            self.edit(|i| i.insert(&text));
        }
    }

    /// Returns true when the app should quit.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && key.code == KeyCode::Char('c') {
            return true;
        }
        self.notice = None;

        if let Some(share) = &self.share {
            // Dropping the share cancels it if it is still running.
            if key.code == KeyCode::Esc || (key.code == KeyCode::Enter && share.finished()) {
                self.share = None;
            }
            return false;
        }

        match key.code {
            KeyCode::Esc => return true,
            KeyCode::Enter => self.share_selected(),
            KeyCode::Char('o') if ctrl => self.open_selected(),

            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Char('p') if ctrl => self.move_selection(-1),
            KeyCode::Char('n') if ctrl => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-(self.page_size as isize)),
            KeyCode::PageDown => self.move_selection(self.page_size as isize),
            KeyCode::Home => self.select_edge(false),
            KeyCode::End => self.select_edge(true),

            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Char('b') if ctrl => self.input.left(),
            KeyCode::Char('f') if ctrl => self.input.right(),
            KeyCode::Char('a') if ctrl => self.input.cursor = 0,
            KeyCode::Char('e') if ctrl => self.input.cursor = self.input.text.len(),

            KeyCode::Backspace if alt => self.edit(Input::delete_word),
            KeyCode::Backspace => self.edit(Input::backspace),
            KeyCode::Delete => self.edit(Input::delete),
            KeyCode::Char('h') if ctrl => self.edit(Input::backspace),
            KeyCode::Char('w') if ctrl => self.edit(Input::delete_word),
            KeyCode::Char('u') if ctrl => self.edit(Input::delete_to_start),
            KeyCode::Char('k') if ctrl => self.edit(Input::delete_to_end),
            KeyCode::Char(c) if !ctrl && !alt => {
                self.edit(|i| i.insert(c.encode_utf8(&mut [0; 4])));
            }
            _ => {}
        }
        false
    }

    /// The selected book's cover, ready to draw, if it has one and the terminal can show it.
    pub fn selected_cover(&mut self) -> Option<&mut StatefulProtocol> {
        let path = self.selected_book()?.path.clone();
        if !self.cover_cache.contains_key(&path) {
            if self.cover_cache.len() >= COVER_CACHE_MAX {
                self.cover_cache.clear();
            }
            let cover = self.load_cover(&path);
            self.cover_cache.insert(path.clone(), cover);
        }
        self.cover_cache.get_mut(&path)?.as_mut()
    }

    fn load_cover(&self, path: &str) -> Option<StatefulProtocol> {
        let picker = self.picker.as_ref()?;
        let book = &self.books[*self.by_path.get(path)?];
        // Older indexes stored absolute cover paths; `join` keeps those working because
        // joining an absolute path replaces the base.
        let file = self.root.join(book.cover.as_ref()?);
        let image = image::ImageReader::open(file)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?;
        Some(picker.new_resize_protocol(image))
    }
}

/// Hand `file` to the desktop's default application for its type.
fn open_with_default_app(file: &std::path::Path) -> std::io::Result<()> {
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut cmd = Command::new("cmd");
        // The empty string is the window title `start` would otherwise take the path for.
        cmd.args(["/C", "start", ""]);
        cmd
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = cmd.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "the opener exited with {status}"
        )))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::mpsc::{self, Sender};

    pub fn book(path: &str, title: &str, author: &str) -> Book {
        Book {
            path: path.into(),
            title: title.into(),
            author: author.into(),
            ..Default::default()
        }
    }

    pub fn app(books: Vec<Book>) -> (App, Sender<IndexUpdate>) {
        let (tx, rx) = mpsc::channel();
        (App::new(books, rx, PathBuf::from("/lib")), tx)
    }

    pub fn library() -> Vec<Book> {
        vec![
            book("sf/dune.epub", "Dune", "Frank Herbert"),
            book(
                "sf/children_of_dune.epub",
                "Children of Dune",
                "Frank Herbert",
            ),
            book("sf/hyperion.epub", "Hyperion", "Dan Simmons"),
            book("misc/untitled_scan.pdf", "", ""),
            book("lit/emma.mobi", "Emma", "Jane Austen"),
            book("lit/wuthering.epub", "Wuthering Heights", "Emily Brontë"),
        ]
    }

    fn titles(a: &App) -> Vec<&str> {
        a.matches()
            .iter()
            .map(|&i| a.book(i).display_title())
            .collect()
    }

    /// Ground truth: search every book from scratch, no layers.
    fn brute(a: &App, filter: &str) -> Vec<String> {
        let all: Vec<u32> = (0..a.books.len() as u32).collect();
        a.search(&all, &Query::parse(filter))
            .iter()
            .map(|&i| a.book(i).display_title().to_string())
            .collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_text(a: &mut App, text: &str) {
        for c in text.chars() {
            a.handle_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn sorted_by_displayed_title() {
        let (a, _tx) = app(library());
        assert_eq!(
            titles(&a),
            [
                "Children of Dune",
                "Dune",
                "Emma",
                "Hyperion",
                "untitled_scan.pdf",
                "Wuthering Heights"
            ]
        );
    }

    #[test]
    fn incremental_filter_matches_brute_force_through_edits() {
        let (mut a, _tx) = app(library());
        // Type, backspace, retype, replace, clear: every step must equal a fresh search.
        let steps = [
            "d",
            "du",
            "dun",
            "dune",
            "dune ",
            "dune h",
            "dune he",
            "dune h",
            "dune ",
            "dune c",
            "dune",
            "fr",
            "frank",
            "frank s",
            "",
            "UNTITLED",
            "untitled scan",
            "zzz",
            "a",
            "dan",
            "jane austen",
            "jane",
            "e",
            "em",
            " em",
            "",
        ];
        for s in steps {
            a.set_filter(s);
            assert_eq!(titles(&a), brute(&a, s), "filter {s:?}");
        }
    }

    #[test]
    fn title_matches_come_first() {
        let (mut a, _tx) = app(library());
        a.set_filter("dune");
        assert_eq!(titles(&a), ["Dune", "Children of Dune"]);
        a.set_filter("e");
        assert_eq!(titles(&a)[0], "Emma");
    }

    #[test]
    fn search_ignores_diacritics_and_underscores() {
        let (mut a, _tx) = app(library());
        a.set_filter("bronte");
        assert_eq!(titles(&a), ["Wuthering Heights"]);
        a.set_filter("untitled scan");
        assert_eq!(titles(&a), ["untitled_scan.pdf"]);
        a.set_filter("children_of");
        assert_eq!(titles(&a), ["Children of Dune"]);
    }

    #[test]
    fn new_filter_resets_selection_to_top() {
        let (mut a, _tx) = app(library());
        a.handle_key(key(KeyCode::End));
        assert_eq!(a.selected, Some(5));
        a.set_filter("e");
        assert_eq!(a.selected, Some(0));
        a.set_filter("zzz");
        assert_eq!(a.selected, None);
        a.handle_key(key(KeyCode::Down)); // no panic on an empty view
        a.handle_key(key(KeyCode::PageUp));
        assert_eq!(a.selected, None);
    }

    #[test]
    fn index_updates_keep_cursor_on_same_book() {
        let (mut a, tx) = app(library());
        a.set_filter("herbert");
        a.handle_key(key(KeyCode::Down));
        assert_eq!(a.selected_book().unwrap().title, "Dune");
        // A new book sorting before the selection, plus a removal, shifts positions.
        tx.send(IndexUpdate::Book(book(
            "sf/chapterhouse.epub",
            "Chapterhouse: Dune",
            "Frank Herbert",
        )))
        .unwrap();
        tx.send(IndexUpdate::Removed("lit/emma.mobi".into()))
            .unwrap();
        assert!(a.poll_background());
        assert_eq!(a.book_count(), 6);
        assert_eq!(a.matches().len(), 3);
        assert_eq!(a.selected_book().unwrap().title, "Dune");
        assert_eq!(a.by_path.len(), a.books.len());
        for (i, b) in a.books.iter().enumerate() {
            assert_eq!(a.by_path[&b.path], i);
        }
        assert!(!a.poll_background());
    }

    #[test]
    fn updated_book_is_replaced_not_duplicated() {
        let (mut a, tx) = app(library());
        tx.send(IndexUpdate::Book(book(
            "misc/untitled_scan.pdf",
            "Field Notes",
            "Anon",
        )))
        .unwrap();
        a.poll_background();
        assert_eq!(a.book_count(), 6);
        a.set_filter("field");
        assert_eq!(titles(&a), ["Field Notes"]);
    }

    #[test]
    fn indexer_finishing_ends_busy_state() {
        let (mut a, tx) = app(library());
        assert!(a.is_busy());
        drop(tx);
        assert!(a.poll_background());
        assert!(!a.is_busy());
        assert!(!a.poll_background());
    }

    #[test]
    fn line_editing() {
        let (mut a, _tx) = app(library());
        type_text(&mut a, "frank herbert  ");
        a.handle_key(ctrl('w'));
        assert_eq!(a.input.text(), "frank ");
        a.handle_key(ctrl('w'));
        assert_eq!(a.input.text(), "");

        // Fix a typo in the middle without retyping the rest.
        type_text(&mut a, "dnue hérb");
        for _ in 0..8 {
            a.handle_key(key(KeyCode::Left));
        }
        a.handle_key(key(KeyCode::Delete));
        a.handle_key(key(KeyCode::Right));
        type_text(&mut a, "n");
        assert_eq!(a.input.text(), "dune hérb");
        assert_eq!(titles(&a), ["Dune", "Children of Dune"]);

        a.handle_key(ctrl('e'));
        for _ in 0..3 {
            a.handle_key(key(KeyCode::Backspace));
        }
        assert_eq!(a.input.text(), "dune h");
        a.handle_key(ctrl('a'));
        a.handle_key(key(KeyCode::Backspace)); // nothing before the cursor
        a.handle_key(ctrl('k'));
        assert_eq!(a.input.text(), "");
        assert_eq!(a.matches().len(), 6);
    }

    #[test]
    fn moving_the_cursor_keeps_the_selection() {
        let (mut a, _tx) = app(library());
        type_text(&mut a, "dune");
        a.handle_key(key(KeyCode::Down));
        a.handle_key(key(KeyCode::Left));
        assert_eq!(a.selected, Some(1));
    }

    #[test]
    fn ctrl_chars_are_not_typed_into_filter() {
        let (mut a, _tx) = app(library());
        a.handle_key(ctrl('x'));
        a.handle_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
        assert_eq!(a.input.text(), "D");
        assert!(a.handle_key(ctrl('c')));
    }

    #[test]
    fn paste_never_acts_as_enter() {
        let (mut a, _tx) = app(library());
        a.handle_paste("Children of\nDune\n");
        assert_eq!(a.input.text(), "Children of Dune ");
        assert!(a.share.is_none());
        assert_eq!(titles(&a), ["Children of Dune"]);
    }

    #[test]
    fn missing_file_is_reported_not_shared() {
        let (mut a, _tx) = app(library());
        a.handle_key(key(KeyCode::Enter));
        assert!(a.share.is_none());
        assert_eq!(
            a.notice.as_ref().unwrap().text,
            "sf/children_of_dune.epub is no longer there"
        );
        a.handle_key(key(KeyCode::Down));
        assert!(a.notice.is_none());
    }

    #[test]
    fn share_modal_swallows_keys_until_closed() {
        use crate::share::Stage;
        let (mut a, _tx) = app(library());
        a.share = Some(Share::stub("dune.epub", None, Stage::Waiting));
        assert!(!a.handle_key(key(KeyCode::Char('x'))));
        a.handle_key(key(KeyCode::Enter)); // still running: Enter does nothing
        assert!(a.share.is_some() && a.input.text().is_empty());
        assert!(!a.handle_key(key(KeyCode::Esc)));
        assert!(a.share.is_none());

        a.share = Some(Share::stub("dune.epub", None, Stage::Done));
        a.handle_key(key(KeyCode::Enter));
        assert!(a.share.is_none());
    }
}
