# booksearch

A fast terminal UI for searching and sharing the ebooks you already have on disk.

`booksearch` walks the current directory, builds a local index of every ebook
it finds, and gives you instant typeahead search over titles, authors, and
filenames. Pick a book and hit Enter to send it to someone via
[magic-wormhole](https://github.com/magic-wormhole/magic-wormhole) without
uploading anywhere or signing up for anything.

```
> dune
  2/6 ───────────────────────────────────────────────────────────────────────────────
▌ Dune  Frank Herbert                epub │ Dune
  Children of Dune  Frank Herbert    epub │ Frank Herbert
                                          │
                                          │ 1.2 MB · sf/dune.epub
                                          │
                                          │ Publisher Ace Books
                                          │ Published 1965-08-01
                                          │ Tags      Science Fiction, Classics
                                          │
                                          │ Set on the desert planet Arrakis.
  ↑↓ select · enter share · ctrl-o open · esc quit
```

In a terminal with image support the book's cover is shown above the details.

## Why this exists

Calibre and Calibre Web are great if you want a managed library: a single
canonical "library folder" that Calibre owns, with files renamed and
reorganised into its own structure. That model is wrong if you already have
a folder tree of ebooks you've curated yourself, or if your collection lives
on a NAS that other tools also touch.

`booksearch` is built around a different premise:

- **Your files stay exactly where they are.** Nothing is moved, copied, or
  renamed.
- **Your files are never modified.** Metadata is read, not written back.
- **The index is a sidecar.** A single SQLite file (`.booksearch.db`) and a
  cover cache (`.booksearch_covers/`) live in the directory you ran it in.
  Delete those two and the tool leaves no trace.
- **Search is local and instant.** No server, no account, no network unless
  you explicitly choose to share a file.

### Compared to Calibre / Calibre Web

| | booksearch | Calibre / Calibre Web |
|---|---|---|
| Touches your files | Never | Renames, reorganises, can rewrite metadata |
| Library layout | Your existing folder tree | Calibre's own structure |
| Search UI | TUI typeahead | Desktop GUI / web UI |
| Remote access | No | Yes (Calibre Web) |
| Edit metadata | No | Yes |
| Convert formats | No | Yes |
| Send a single book to a friend | One keystroke (wormhole) | Email plugin / download link |
| Dependencies | One binary (+ optional `ebook-meta` for non-epub) | Full Calibre install |
| Where the index lives | `.booksearch.db` next to your books | Calibre's library database |

If you want a complete library manager, use Calibre. If you want fast search
over an existing folder tree without anything being modified, use this.

## Prerequisites

- **Rust toolchain** (1.92 or newer) to build from source.
- **A terminal.** Cover images render best in
  [kitty](https://sw.kovidgoyal.net/kitty/),
  [WezTerm](https://wezfurlong.org/wezterm/), iTerm2, or any terminal that
  supports the kitty graphics protocol, iTerm2 inline images, or sixel.
  Other terminals fall back to half-block rendering or skip covers.
- **Calibre's `ebook-meta` CLI** is required *only* if you want to index
  non-EPUB formats (`.azw3`, `.azw`, `.mobi`, `.pdf`, `.fb2`, `.lit`,
  `.lrf`, `.kfx`). EPUB files are parsed in-process with
  [`rbook`](https://crates.io/crates/rbook) and need no external tools.
  - macOS: `brew install --cask calibre`
  - Debian/Ubuntu: `sudo apt install calibre`
  - Or download from [calibre-ebook.com](https://calibre-ebook.com/download)
  - Make sure `ebook-meta` is on your `PATH`.

The recipient on the other end of a magic-wormhole transfer needs a
wormhole client — install instructions at
<https://github.com/magic-wormhole/magic-wormhole>.

## Install

```sh
git clone https://github.com/rahimnathwani/booksearch
cd booksearch
cargo install --path .
```

This puts a `booksearch` binary in `~/.cargo/bin/`.

## Usage

```sh
booksearch /path/to/your/ebooks
```

With no argument it searches the current folder. `booksearch --help` lists
the options and keys.

The first run scans the directory tree and indexes every supported file in
the background. The TUI starts immediately; you can search while indexing
is still in progress and books appear as soon as they're parsed. Subsequent
runs only re-parse files whose size or mtime has changed.

### Keys

| Key | Action |
|---|---|
| (any character) | Type into the filter; results update instantly |
| ↑ / ↓, Ctrl-P / Ctrl-N | Move selection |
| PgUp / PgDn | Move selection by one screen |
| Home / End | Jump to first / last result |
| Enter | Share the selected book via magic-wormhole |
| Ctrl-O | Open the selected book in its default app |
| ← / →, Ctrl-B / Ctrl-F | Move the cursor within the filter |
| Ctrl-A / Ctrl-E | Cursor to start / end of the filter |
| Backspace / Delete | Delete the character before / under the cursor |
| Ctrl-W, Alt-Backspace | Delete the word before the cursor |
| Ctrl-U / Ctrl-K | Delete from the cursor to the start / end |
| Esc (in browse) | Quit |
| Esc (in share modal) | Cancel transfer and return to browse |
| Ctrl-C | Quit |

Pasted text goes into the filter with line breaks turned into spaces, so a
pasted title never triggers a share.

### Search behaviour

Filter terms are split on whitespace and matched as a logical AND. Each
term is a substring match against the book's title, its author(s), and the
file name. Matching ignores:

- **Case**: `dune` finds `Dune`.
- **Accents**: `bronte` finds `Brontë`, `garcia marquez` finds
  `García Márquez`.
- **Apostrophes and underscores**: `obrien` finds `O’Brien`, and `_` in a
  file name counts as a space.

Results are ranked, then sorted by title:

| Rank | Where the term matched |
|---|---|
| 1 | Start of the title |
| 2 | Start of a word in the title |
| 3 | Inside a word in the title |
| 4 | Author or file name only |

So `dune` lists *Dune* before *Children of Dune*. The matched text is
highlighted in each row.

Typing is incremental: each new character only searches the previous
result set, and editing the filter falls back to the longest cached prefix,
so search stays responsive even with hundreds of thousands of books. A new
query always starts with the selection on the first match.

### Sharing a book

Hit Enter on the selected book. A modal appears with a wormhole code like
`7-crossover-clockwork`. Tell the recipient that code (over any channel —
chat, voice, smoke signals). On their end:

```sh
wormhole receive 7-crossover-clockwork
```

The transfer is end-to-end encrypted. There's no upload step: the bytes
flow directly between the two machines (or via a relay if direct connection
isn't possible). Esc cancels at any time. Mouse capture is off, so you can
select the code with the mouse and copy it. When the terminal is tall enough
the modal also shows the code as a `wormhole-transfer:` QR code.

## What gets stored

In the library folder:

- `.booksearch.db` — SQLite database with the index.
- `.booksearch_covers/` — extracted cover images, one per book, named by
  hash of the relative path. Paths are stored relative to the library, so
  moving or remounting the folder doesn't trigger a re-index.

Both are safe to delete; the next run will rebuild from scratch.

Add this to your `.gitignore` if your ebook directory is under version
control:

```gitignore
.booksearch.db
.booksearch.db-shm
.booksearch.db-wal
.booksearch_covers/
```

## Limitations

- No metadata editing. Use Calibre or a tag editor for that.
- No format conversion.
- No remote access. It's a local terminal app.
- Non-EPUB formats need Calibre's `ebook-meta` on `PATH`. Without it,
  those files are still listed (by filename) but title/author/cover
  won't be populated. They are picked up automatically on the first run
  after you install Calibre.
- A single very large or malformed file can take time to parse. The
  indexer enforces a 60 second timeout and records a placeholder so the
  same file isn't retried on every run; bump `PARSE_TIMEOUT` in
  `src/indexer.rs` if your environment legitimately needs longer.

## Supported formats

EPUB (parsed in-process), plus the following via `ebook-meta`: AZW3, AZW,
MOBI, PDF, FB2, LIT, LRF, KFX.

## Colours

Colours come from your terminal's own 16-colour palette, and the selected
row uses reverse video, so the UI follows your theme, light or dark. Set
[`NO_COLOR`](https://no-color.org) to drop colour altogether.

## Development

```sh
cargo test                                    # unit tests and UI snapshots
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

CI runs the same three commands on Linux and macOS.

| File | Responsibility |
|---|---|
| `src/main.rs` | Command line, terminal setup, event loop |
| `src/app.rs` | State, key handling, incremental filter |
| `src/search.rs` | Folding, matching, ranking, highlights |
| `src/ui.rs` | Drawing |
| `src/indexer.rs` | Background scan and metadata extraction |
| `src/db.rs` | SQLite index |
| `src/share.rs` | magic-wormhole transfer |
| `src/probe.rs` | Terminal image-support detection |

The UI is tested by rendering to an in-memory terminal and comparing with
the snapshots in `src/snapshots/` ([insta](https://insta.rs)). After an
intended UI change, run `INSTA_UPDATE=always cargo test` (or
`cargo insta review`) and commit the updated snapshots.

## License

MIT. See [LICENSE](LICENSE).
