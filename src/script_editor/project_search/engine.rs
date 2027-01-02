//! Searching the text of a project's files. Blocking: run it off the UI thread.
//!
//! What a search holds at once is bounded: files are read a line at a time,
//! results go out file by file through a bounded channel, and the number of
//! matches and the lengths of a line and of its preview are capped. Remote
//! providers read a file whole, so large files are left out.

use engine_fs::virtual_fs as vfs;
use futures::{channel::mpsc, executor::block_on, SinkExt as _};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match;
use regex::bytes::{Regex, RegexBuilder};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The most matches one search lists.
pub const MAX_MATCHES: usize = 2000;
/// Files longer than this are not searched.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Only this much of a line is searched.
const MAX_LINE_BYTES: u64 = 64 * 1024;
/// A preview shows about this many characters, some of them before the match.
const PREVIEW_CHARS: usize = 200;
const PREVIEW_LEAD: usize = 40;

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub pattern: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
}

impl Query {
    /// The expression matched against each line. Whole word means what it
    /// does in the find bar: no word character right before or after.
    pub fn compile(&self) -> Result<Regex, regex::Error> {
        let mut pattern = if self.regex {
            self.pattern.clone()
        } else {
            regex::escape(&self.pattern)
        };
        if self.whole_word {
            pattern = format!(r"\b{{start-half}}(?:{pattern})\b{{end-half}}");
        }
        RegexBuilder::new(&pattern)
            .case_insensitive(!self.case_sensitive)
            .build()
    }
}

/// One match; a line with several has one for each.
#[derive(Clone, Debug, PartialEq)]
pub struct LineMatch {
    /// 1-based.
    pub line: usize,
    /// 1-based, in characters.
    pub column: usize,
    /// The part of the line around the match.
    pub preview: String,
    /// The match within `preview`, in bytes.
    pub highlight: Range<usize>,
}

#[derive(Clone, Debug)]
pub struct FileMatches {
    pub path: PathBuf,
    /// The path within the project, with forward slashes.
    pub relative: String,
    pub matches: Vec<LineMatch>,
}

/// How a search ended.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    /// It stopped at [`MAX_MATCHES`].
    pub limit_reached: bool,
    /// Files left out for their size.
    pub too_large: usize,
    /// Files that could not be read.
    pub unreadable: usize,
}

#[derive(Debug)]
pub enum SearchEvent {
    File(FileMatches),
    Done(Summary),
    /// The files could not be listed.
    Failed(String),
}

pub struct Search {
    pub root: PathBuf,
    pub regex: Regex,
    /// Whether names starting with a dot are searched. `.git` never is.
    pub show_hidden: bool,
    /// Text to search instead of what is stored: open files with unsaved
    /// changes.
    pub unsaved: HashMap<PathBuf, String>,
    pub cancel: Arc<AtomicBool>,
}

/// The state of one running search.
struct Run {
    search: Search,
    events: mpsc::Sender<SearchEvent>,
    found: usize,
    summary: Summary,
}

/// Whether the search goes on.
#[derive(PartialEq)]
enum Flow {
    Continue,
    Stop,
}

impl Search {
    /// Runs to the end, the limit, or until `cancel` is set or the receiver is
    /// dropped. Waits while the receiver is behind.
    pub fn run(self, events: mpsc::Sender<SearchEvent>) {
        let mut run = Run {
            search: self,
            events,
            found: 0,
            summary: Summary::default(),
        };
        let listed = if vfs::is_remote() {
            run.manifest()
        } else {
            run.walk();
            Ok(())
        };
        if run.cancelled() {
            return;
        }
        let last = match listed {
            Ok(()) => SearchEvent::Done(run.summary),
            Err(error) => SearchEvent::Failed(error),
        };
        run.send(last);
    }
}

impl Run {
    fn cancelled(&self) -> bool {
        self.search.cancel.load(Ordering::Relaxed)
    }

    fn send(&mut self, event: SearchEvent) -> Flow {
        match block_on(self.events.send(event)) {
            Ok(()) => Flow::Continue,
            Err(_) => Flow::Stop,
        }
    }

    /// A project on this machine, walked as ripgrep walks it.
    fn walk(&mut self) {
        let root = self.search.root.clone();
        let walker = ignore::WalkBuilder::new(&root)
            .hidden(!self.search.show_hidden)
            // `.gitignore` counts without a repository too.
            .require_git(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .sort_by_file_name(|a, b| a.cmp(b))
            .build();
        for entry in walker {
            if self.cancelled() {
                return;
            }
            let Ok(entry) = entry else {
                self.summary.unreadable += 1;
                continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(&root).unwrap_or(path);
            let relative = relative.to_string_lossy().replace('\\', "/");
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            if self.file(path.to_path_buf(), relative, size) == Flow::Stop {
                return;
            }
        }
    }

    /// A project served over the network: its list of files, less what its
    /// `.gitignore` files ignore.
    fn manifest(&mut self) -> Result<(), String> {
        let root = self.search.root.clone();
        let mut entries = vfs::manifest(&root).map_err(|error| error.to_string())?;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let full = |relative: &str| {
            if vfs::is_cloud_path(&root) {
                PathBuf::from(vfs::cloud_join(&root.to_string_lossy(), relative))
            } else {
                root.join(relative)
            }
        };
        let mut rules = IgnoreRules::default();
        for entry in &entries {
            if self.cancelled() {
                return Ok(());
            }
            let (folder, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
            if !entry.is_dir && name == ".gitignore" {
                if let Ok(text) = vfs::read_to_string(&full(&entry.path)) {
                    rules.add(folder, &text);
                }
            }
        }
        for entry in entries {
            if self.cancelled() {
                return Ok(());
            }
            if entry.is_dir || rules.skips(&entry.path, self.search.show_hidden) {
                continue;
            }
            let path = full(&entry.path);
            if self.file(path, entry.path, entry.size) == Flow::Stop {
                break;
            }
        }
        Ok(())
    }

    /// Searches one file and sends what it has.
    fn file(&mut self, path: PathBuf, relative: String, size: u64) -> Flow {
        let room = MAX_MATCHES - self.found;
        let cancel = self.search.cancel.clone();
        let result = if let Some(text) = self.search.unsaved.get(&path) {
            search_reader(text.as_bytes(), &self.search.regex, room, &cancel)
        } else if size > MAX_FILE_BYTES {
            self.summary.too_large += 1;
            return Flow::Continue;
        } else {
            match vfs::open_read(&path) {
                Ok(file) => {
                    let file = BufReader::new(file.take(MAX_FILE_BYTES));
                    search_reader(file, &self.search.regex, room, &cancel)
                }
                Err(error) => Err(std::io::Error::other(error.to_string())),
            }
        };
        let (matches, more) = match result {
            Ok(found) => found,
            Err(_) => {
                self.summary.unreadable += 1;
                return Flow::Continue;
            }
        };
        if self.cancelled() {
            return Flow::Stop;
        }
        self.found += matches.len();
        self.summary.limit_reached |= more;
        if !matches.is_empty() {
            let file = FileMatches {
                path,
                relative,
                matches,
            };
            if self.send(SearchEvent::File(file)) == Flow::Stop {
                return Flow::Stop;
            }
        }
        if more {
            Flow::Stop
        } else {
            Flow::Continue
        }
    }
}

/// Up to `room` matches in `reader`, and whether it has more than that. A
/// file with a NUL byte is binary and has none.
fn search_reader(
    mut reader: impl BufRead,
    regex: &Regex,
    room: usize,
    cancel: &AtomicBool,
) -> std::io::Result<(Vec<LineMatch>, bool)> {
    let mut matches = Vec::new();
    let mut line = Vec::new();
    let mut number = 0;
    let mut more = false;
    while !cancel.load(Ordering::Relaxed) {
        line.clear();
        if (&mut reader)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        number += 1;
        if line.contains(&0) {
            return Ok((Vec::new(), false));
        }
        if line.last() != Some(&b'\n') && line.len() as u64 == MAX_LINE_BYTES {
            reader.skip_until(b'\n')?;
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        // A byte order mark is not part of the first line.
        let text = match number {
            1 => line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line),
            _ => &line,
        };
        // Past the limit the rest is still read, to find out if it is binary.
        if more {
            continue;
        }
        for found in regex.find_iter(text).filter(|found| !found.is_empty()) {
            if matches.len() == room {
                more = true;
                break;
            }
            matches.push(line_match(text, number, found.range()));
        }
    }
    Ok((matches, more))
}

fn line_match(line: &[u8], number: usize, found: Range<usize>) -> LineMatch {
    let before = String::from_utf8_lossy(&line[..found.start]);
    let column = before.chars().count() + 1;
    let skipped = (column - 1).saturating_sub(PREVIEW_LEAD);
    let mut preview: String = before.chars().skip(skipped).collect();
    if skipped == 0 {
        preview = preview.trim_start().to_owned();
    }
    let start = preview.len();
    let room = PREVIEW_CHARS.saturating_sub(preview.chars().count());
    let hit = String::from_utf8_lossy(&line[found.clone()]);
    preview.extend(hit.chars().take(room));
    let end = preview.len();
    let room = PREVIEW_CHARS.saturating_sub(preview.chars().count());
    let after = String::from_utf8_lossy(&line[found.end..]);
    preview.extend(after.chars().take(room));
    LineMatch {
        line: number,
        column,
        preview,
        highlight: start..end,
    }
}

/// The `.gitignore` files of a project, by the folder each is in.
#[derive(Default)]
struct IgnoreRules {
    folders: HashMap<String, Gitignore>,
}

impl IgnoreRules {
    /// `folder` is relative to the project, empty for its top.
    fn add(&mut self, folder: &str, text: &str) {
        let mut builder = GitignoreBuilder::new(Path::new(folder));
        for line in text.lines() {
            // A line git would not understand ignores nothing.
            let _ = builder.add_line(None, line);
        }
        if let Ok(rules) = builder.build() {
            self.folders.insert(folder.to_owned(), rules);
        }
    }

    /// Whether the file at `relative` is left out: by a rule for it or for a
    /// folder it is in, the nearest `.gitignore` deciding.
    fn skips(&self, relative: &str, show_hidden: bool) -> bool {
        let mut end = 0;
        for name in relative.split('/') {
            let start = end;
            end += name.len();
            if name == ".git" || (!show_hidden && name.starts_with('.')) {
                return true;
            }
            let path = &relative[..end];
            let is_dir = end < relative.len();
            let mut folder = &relative[..start.saturating_sub(1)];
            loop {
                if let Some(rules) = self.folders.get(folder) {
                    match rules.matched(path, is_dir) {
                        Match::Ignore(_) => return true,
                        Match::Whitelist(_) => break,
                        Match::None => {}
                    }
                }
                if folder.is_empty() {
                    break;
                }
                folder = folder.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
            end += 1;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::disallowed_methods, reason = "the tests make their own files")]

    use super::*;

    fn query(pattern: &str) -> Query {
        Query {
            pattern: pattern.into(),
            ..Query::default()
        }
    }

    fn search(text: &str, query: Query, room: usize) -> (Vec<LineMatch>, bool) {
        let regex = query.compile().unwrap();
        search_reader(text.as_bytes(), &regex, room, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn case_whole_word_and_regex() {
        let text = "Foo foo food\n  a.b axb\n";
        assert_eq!(search(text, query("foo"), 10).0.len(), 3);
        let exact = Query {
            case_sensitive: true,
            whole_word: true,
            ..query("foo")
        };
        let (matches, _) = search(text, exact, 10);
        assert_eq!((matches.len(), matches[0].column), (1, 5));
        assert_eq!(search(text, query("a.b"), 10).0.len(), 1);
        let regex = Query {
            regex: true,
            ..query("a.b")
        };
        assert_eq!(search(text, regex, 10).0.len(), 2);
        let empty = Query {
            regex: true,
            ..query("x*")
        };
        assert_eq!(search("abc\n", empty, 10).0, Vec::new());
    }

    #[test]
    fn previews_columns_and_limits() {
        let long = format!("{}né needle{}\r\n", "é".repeat(100), "z".repeat(500));
        let (matches, more) = search(&long, query("needle"), 10);
        let found = &matches[0];
        assert!(!more);
        assert_eq!(found.column, 104);
        assert_eq!(&found.preview[found.highlight.clone()], "needle");
        assert_eq!(found.preview.chars().count(), PREVIEW_CHARS);
        let (matches, more) = search("a a a\na\n", query("a"), 2);
        assert_eq!((matches.len(), more), (2, true));
        assert_eq!(search("needle\n\0", query("needle"), 10).0, Vec::new());
        // The rest of a very long line is passed over, not read as new lines.
        let huge = format!("{}needle\nneedle\n", "x".repeat(MAX_LINE_BYTES as usize));
        let (matches, _) = search(&huge, query("needle"), 10);
        assert_eq!((matches.len(), matches[0].line), (1, 2));
    }

    #[test]
    fn gitignore_rules_of_a_served_project() {
        let mut rules = IgnoreRules::default();
        rules.add("", "target/\n*.log\n");
        rules.add("sub", "!keep.log\nlocal.txt\n");
        for skipped in [
            "target/a.rs",
            "a.log",
            "sub/other.log",
            "sub/local.txt",
            ".git/x",
        ] {
            assert!(rules.skips(skipped, true), "{skipped}");
        }
        for searched in ["src/a.rs", "sub/keep.log", "local.txt", ".env"] {
            assert!(!rules.skips(searched, true), "{searched}");
        }
        assert!(rules.skips(".env", false));
    }

    #[test]
    fn a_project_is_walked_without_ignored_and_binary_files() {
        let root = std::env::temp_dir().join(format!("pulsar_search_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("ignored")).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(root.join("ignored/a.txt"), "needle").unwrap();
        std::fs::write(root.join("b.bin"), b"needle\0").unwrap();
        std::fs::write(root.join("c.txt"), "needle on disk").unwrap();
        std::fs::write(root.join("d.txt"), "nothing").unwrap();
        let search = Search {
            root: root.clone(),
            regex: query("needle").compile().unwrap(),
            show_hidden: false,
            unsaved: HashMap::from([(root.join("d.txt"), "needle unsaved".to_owned())]),
            cancel: Arc::default(),
        };
        let (events, received) = mpsc::channel(16);
        search.run(events);
        let mut found = Vec::new();
        for event in block_on(futures::StreamExt::collect::<Vec<_>>(received)) {
            match event {
                SearchEvent::File(file) => {
                    found.push((file.relative, file.matches[0].preview.clone()));
                }
                SearchEvent::Done(summary) => assert_eq!(summary, Summary::default()),
                SearchEvent::Failed(error) => panic!("{error}"),
            }
        }
        assert_eq!(
            found,
            [
                ("c.txt".to_owned(), "needle on disk".to_owned()),
                ("d.txt".to_owned(), "needle unsaved".to_owned()),
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
