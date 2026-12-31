use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use helix_core::fuzzy::fuzzy_match;
use helix_core::unicode::width::{UnicodeWidthChar, UnicodeWidthStr};
use helix_core::Position;
use helix_view::document::Mode;
use helix_view::editor::Action;
use helix_view::graphics::{CursorKind, Modifier, Rect, Style};
use helix_view::info::Info;
use helix_view::input::{KeyEvent, MouseEventKind};
use helix_view::keyboard::{KeyCode, KeyModifiers};
use helix_view::sidebar::{SidebarFocus, SidebarState};
use helix_view::Editor;
use ignore::gitignore::GitignoreBuilder;
use ignore::WalkBuilder;
use tui::buffer::Buffer as Surface;

use crate::commands;
use crate::ui::{self, menu::Item, Select};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub path: PathBuf,
    pub depth: usize,
    pub kind: EntryKind,
    pub expanded: bool,
}

struct RowText {
    full: String,
    label_prefix: Option<String>,
    indent: String,
    mark: String,
    marker: &'static str,
    icon: &'static str,
    name: String,
}

impl RowText {
    fn full(&self) -> &str {
        &self.full
    }

    fn width(&self) -> usize {
        self.full.width()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitFileStatus {
    Untracked,
    Modified,
    Conflict,
    Renamed,
    Deleted,
}

#[derive(Debug, Clone)]
struct FileClipboard {
    paths: Vec<PathBuf>,
    cut: bool,
}

#[derive(Debug, Clone)]
struct SearchCache {
    root: PathBuf,
    epoch: u64,
    built_at: Instant,
    entries: Vec<PathBuf>,
}

struct SearchIndexUpdate {
    generation: u64,
    root: PathBuf,
    epoch: u64,
    entries: Vec<PathBuf>,
}

struct GitStatusUpdate {
    paths: Vec<PathBuf>,
    full: bool,
    statuses: HashMap<PathBuf, GitFileStatus>,
}

#[derive(Debug, Clone)]
enum FsUndo {
    Created(Vec<PathBuf>),
    Moved(Vec<(PathBuf, PathBuf)>),
    Copied(Vec<PathBuf>),
    Trashed(Vec<(PathBuf, PathBuf)>),
}

pub struct FileTree {
    pub root: PathBuf,
    pub rows: Vec<Row>,
    pub cursor: usize,
    pub scroll: usize,
    viewport_height: usize,
    scroll_accel: ui::scroll::ScrollAccelerator,
    pub filter: String,
    filter_cursor: usize,
    cursor_pos: Option<Position>,
    pub search_mode: bool,
    pub command_mode: bool,
    pub overflow_hint: Option<String>,
    g_pending: bool,
    pub dirty_only: bool,
    show_ignored: bool,
    marked: HashSet<PathBuf>,
    undo_log: Arc<Mutex<Vec<FsUndo>>>,
    search_cache: Option<SearchCache>,
    search_rx: Option<Receiver<SearchIndexUpdate>>,
    search_generation: u64,
    search_pending: bool,
    git_status: HashMap<PathBuf, GitFileStatus>,
    ignored_paths: HashSet<PathBuf>,
    git_status_root: Option<PathBuf>,
    git_status_epoch: Option<u64>,
    git_status_last_refresh: Option<Instant>,
    git_status_rx: Option<Receiver<GitStatusUpdate>>,
    clipboard: Option<FileClipboard>,
    labels: Option<Vec<(String, usize)>>,
    label_prefix: Option<char>,
    horizontal_scroll: usize,
}

impl FileTree {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            rows: Vec::new(),
            cursor: 0,
            scroll: 0,
            viewport_height: 0,
            scroll_accel: Default::default(),
            filter: String::new(),
            filter_cursor: 0,
            cursor_pos: None,
            search_mode: false,
            command_mode: false,
            overflow_hint: None,
            g_pending: false,
            dirty_only: false,
            show_ignored: true,
            marked: HashSet::new(),
            undo_log: Arc::new(Mutex::new(Vec::new())),
            search_cache: None,
            search_rx: None,
            search_generation: 0,
            search_pending: false,
            git_status: HashMap::new(),
            ignored_paths: HashSet::new(),
            git_status_root: None,
            git_status_epoch: None,
            git_status_last_refresh: None,
            git_status_rx: None,
            clipboard: None,
            labels: None,
            label_prefix: None,
            horizontal_scroll: 0,
        }
    }

    pub fn rebuild(&mut self, editor: &Editor, state: &SidebarState) {
        if !self.filter.is_empty() {
            self.rebuild_search(editor.sidebar.refresh_epoch);
            return;
        }
        self.search_rx = None;
        self.search_pending = false;
        let root = self.root.clone();
        self.rebuild_with(&root, &state.expanded, |path| {
            ui::directory_entries(path, editor)
        });
    }

    fn rebuild_search(&mut self, epoch: u64) {
        let has_cache = self
            .search_cache
            .as_ref()
            .is_some_and(|cache| cache.root == self.root);
        if has_cache {
            self.apply_search_filter();
        } else {
            self.rows.clear();
            self.cursor = 0;
            self.scroll = 0;
        }
        self.ensure_search_index(epoch);
    }

    fn ensure_search_index(&mut self, epoch: u64) {
        let root = self.root.clone();
        let cache_valid = self.search_cache.as_ref().is_some_and(|cache| {
            cache.root == root && cache.epoch == epoch && cache.built_at.elapsed().as_secs() < 10
        });
        if cache_valid || self.search_pending {
            return;
        }

        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        let (tx, rx) = std::sync::mpsc::channel();
        let runtime = tokio::runtime::Handle::current();
        let worker_root = root.clone();
        std::thread::spawn(move || {
            let mut entries = Vec::new();
            for entry in WalkBuilder::new(&worker_root)
                .hidden(false)
                .parents(true)
                .ignore(true)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .follow_links(false)
                .filter_entry(|entry| {
                    !matches!(
                        entry.file_name().to_str(),
                        Some(".git" | ".pijul" | ".jj" | ".hg" | ".svn")
                    )
                })
                .build()
                .filter_map(Result::ok)
                .take(50_000)
            {
                let path = entry.path();
                if path != worker_root {
                    entries.push(path.to_path_buf());
                }
            }
            let _ = tx.send(SearchIndexUpdate {
                generation,
                root: worker_root,
                epoch,
                entries,
            });
            let _guard = runtime.enter();
            helix_event::request_redraw();
        });
        self.search_rx = Some(rx);
        self.search_pending = true;
    }

    fn poll_search_index(&mut self) {
        let Some(receiver) = &self.search_rx else {
            return;
        };
        match receiver.try_recv() {
            Ok(update) if update.generation == self.search_generation => {
                self.search_cache = Some(SearchCache {
                    root: update.root,
                    epoch: update.epoch,
                    built_at: Instant::now(),
                    entries: update.entries,
                });
                self.search_rx = None;
                self.search_pending = false;
                if !self.filter.is_empty() {
                    self.apply_search_filter();
                }
            }
            Ok(_) => {
                self.search_rx = None;
                self.search_pending = false;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.search_rx = None;
                self.search_pending = false;
            }
        }
    }

    fn apply_search_filter(&mut self) {
        let root = self.root.clone();
        let candidates = self
            .search_cache
            .as_ref()
            .map(|cache| cache.entries.clone())
            .unwrap_or_default();
        let by_name: HashMap<String, PathBuf> = candidates
            .iter()
            .map(|path| {
                let name = path
                    .strip_prefix(&root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .into_owned();
                (name, path.clone())
            })
            .collect();
        let names: Vec<&str> = by_name.keys().map(String::as_str).collect();
        let matched: Vec<PathBuf> = fuzzy_match(&self.filter, names, true)
            .into_iter()
            .filter_map(|(name, _)| by_name.get(name).cloned())
            .collect();

        let mut keep = HashSet::new();
        for path in matched {
            let mut current = path.as_path();
            keep.insert(current.to_path_buf());
            while let Some(parent) = current.parent() {
                if parent == root || !parent.starts_with(&root) {
                    break;
                }
                keep.insert(parent.to_path_buf());
                current = parent;
            }
        }

        self.ignored_paths.clear();
        let mut rows: Vec<Row> = keep
            .into_iter()
            .map(|path| {
                let relative = path.strip_prefix(&root).unwrap_or(&path);
                let kind = if path.is_dir() {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                };
                Row {
                    depth: relative.components().count().saturating_sub(1),
                    path,
                    kind,
                    expanded: kind == EntryKind::Dir,
                }
            })
            .collect();
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        if self.dirty_only {
            rows.retain(|row| {
                row.kind == EntryKind::File && self.git_status.contains_key(&row.path)
            });
            for row in &mut rows {
                row.depth = 0;
            }
        }
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        self.labels = None;
        self.label_prefix = None;
        self.clamp_scroll();
    }

    pub fn rebuild_with(
        &mut self,
        root: &Path,
        expanded: &HashSet<PathBuf>,
        list: impl Fn(&Path) -> io::Result<Vec<(PathBuf, bool)>>,
    ) {
        fn push_dir(
            rows: &mut Vec<Row>,
            dir: &Path,
            depth: usize,
            expanded: &HashSet<PathBuf>,
            list: &impl Fn(&Path) -> io::Result<Vec<(PathBuf, bool)>>,
        ) {
            let Ok(entries) = list(dir) else {
                return;
            };
            for (path, is_dir) in entries {
                if path.file_name().and_then(|name| name.to_str()) == Some(".git") {
                    continue;
                }
                let is_expanded = is_dir && expanded.contains(&path);
                rows.push(Row {
                    path: path.clone(),
                    depth,
                    kind: if is_dir {
                        EntryKind::Dir
                    } else {
                        EntryKind::File
                    },
                    expanded: is_expanded,
                });
                if is_expanded {
                    push_dir(rows, &path, depth + 1, expanded, list);
                }
            }
        }

        // Dirty-only mode is a flat list of every dirty file, including files
        // that live in collapsed directories. Build it from the status map
        // instead of the expanded tree so nothing is hidden.
        let mut rows = if self.dirty_only {
            // Only report paths that are not ancestors of another dirty path.
            // Those ancestors are directories added for normal tree coloring;
            // the dirty-only view is a flat list of files.
            let dirty_files: Vec<PathBuf> = self
                .git_status
                .keys()
                .filter(|path| {
                    !self
                        .git_status
                        .keys()
                        .any(|other| other != *path && other.starts_with(*path))
                })
                .cloned()
                .collect();
            let mut rows: Vec<Row> = dirty_files
                .into_iter()
                .map(|path| Row {
                    path,
                    depth: 0,
                    kind: EntryKind::File,
                    expanded: false,
                })
                .collect();
            rows.sort_by(|a, b| a.path.cmp(&b.path));
            rows
        } else {
            let mut rows = Vec::new();
            // Only filter rows that are already loaded. Recursively walking the
            // whole workspace on every keystroke can include `.git`, `target`, and
            // huge grammar caches and makes the UI unresponsive.
            push_dir(&mut rows, root, 0, expanded, &list);
            rows
        };
        self.mark_ignored(&rows);
        if !self.filter.is_empty() || !self.show_ignored {
            rows.retain(|row| !self.ignored_paths.contains(&row.path));
        }
        if self.dirty_only {
            rows.retain(|row| {
                row.kind == EntryKind::File && self.git_status.contains_key(&row.path)
            });
            for row in &mut rows {
                row.depth = 0;
            }
        }
        if self.filter.is_empty() {
            self.rows = rows;
        } else {
            // Fuzzy matches keep their tree structure: show matching rows and
            // their ancestor directories, rather than a flat result list.
            let by_name: HashMap<String, PathBuf> = rows
                .iter()
                .map(|row| {
                    let name = row
                        .path
                        .strip_prefix(&self.root)
                        .unwrap_or(&row.path)
                        .to_string_lossy()
                        .into_owned();
                    (name, row.path.clone())
                })
                .collect();
            let names: Vec<&str> = by_name.keys().map(String::as_str).collect();
            let matches: HashSet<PathBuf> = fuzzy_match(&self.filter, names, true)
                .into_iter()
                .filter_map(|(name, _)| by_name.get(name).cloned())
                .collect();
            rows.retain(|row| {
                matches.contains(&row.path)
                    || (row.kind == EntryKind::Dir
                        && matches.iter().any(|path| path.starts_with(&row.path)))
            });
            self.rows = rows;
        }
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        self.labels = None;
        self.label_prefix = None;
        self.clamp_scroll();
    }

    fn mark_ignored(&mut self, rows: &[Row]) {
        self.ignored_paths.clear();
        let mut builder = GitignoreBuilder::new(&self.root);
        let _ = builder.add(self.root.join(".gitignore"));
        let Ok(gitignore) = builder.build() else {
            return;
        };
        for row in rows {
            if gitignore
                .matched_path_or_any_parents(&row.path, row.kind == EntryKind::Dir)
                .is_ignore()
            {
                self.ignored_paths.insert(row.path.clone());
            }
        }
    }

    pub fn git_status_needs_refresh(&self, editor: &Editor) -> bool {
        let interval = if self.dirty_only {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(10)
        };
        self.git_status_root.as_ref() != Some(&self.root)
            || self.git_status_epoch != Some(editor.sidebar.refresh_epoch)
            || self
                .git_status_last_refresh
                .is_none_or(|last| last.elapsed() >= interval)
    }

    pub fn request_git_status(&mut self, editor: &mut Editor) {
        let root = self.root.clone();
        self.git_status_root = Some(root.clone());
        self.git_status_epoch = Some(editor.sidebar.refresh_epoch);
        self.git_status_last_refresh = Some(Instant::now());

        if !editor.config().sidebar.git_status || self.git_status_rx.is_some() {
            return;
        }

        // The status scan runs through `helix-vcs`, which opens the repository
        // in reduced-trust mode. Repository-local filter drivers and hooks are
        // not executed, so tree coloring does not need an explicit Git trust
        // grant (unlike diff providers, which may honor local git config).

        // When the watcher told us what changed, refresh only those paths.
        // Otherwise fall back to a full workspace status scan.
        let mut paths: Vec<PathBuf> = editor.sidebar.refresh_dirs.drain().collect();
        paths.retain(|path| path.starts_with(&root));
        paths.sort();
        let full = paths.is_empty() || paths.iter().any(|path| path == &root);
        if full {
            paths.clear();
        }

        let (tx, rx) = std::sync::mpsc::channel();
        // `request_redraw` uses runtime-local state. Carry the runtime handle
        // into the worker so integration builds do not panic when it completes.
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let statuses = load_git_status(&root, &paths);
            let _ = tx.send(GitStatusUpdate {
                paths,
                full,
                statuses,
            });
            let _guard = runtime.enter();
            helix_event::request_redraw();
        });
        self.git_status_rx = Some(rx);
    }

    pub fn poll_git_status(&mut self, editor: &mut Editor) {
        let Some(receiver) = &self.git_status_rx else {
            return;
        };
        match receiver.try_recv() {
            Ok(update) => {
                let changed = if update.full {
                    let changed = self.git_status != update.statuses;
                    self.git_status = update.statuses;
                    changed
                } else {
                    for path in &update.paths {
                        self.git_status
                            .retain(|entry, _| entry != path && !entry.starts_with(path));
                    }
                    self.git_status.extend(update.statuses);
                    true
                };
                self.git_status_rx = None;
                if changed {
                    if self.dirty_only {
                        self.rebuild_from_editor(editor);
                    }
                    editor.needs_redraw = true;
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.git_status_rx = None;
            }
        }
    }

    pub fn refresh(&mut self, editor: &Editor, state: &SidebarState) {
        let previous = self.rows.get(self.cursor).cloned();
        self.rebuild(editor, state);

        if let Some(previous) = previous {
            if let Some(index) = self.rows.iter().position(|row| row.path == previous.path) {
                self.cursor = index;
            } else {
                self.cursor = self
                    .rows
                    .iter()
                    .rposition(|row| row.depth <= previous.depth)
                    .unwrap_or(0);
            }
        }
        self.clamp_scroll();
    }

    fn row_text(&self, row: &Row, index: usize) -> RowText {
        let marker = match row.kind {
            EntryKind::Dir if row.expanded => "▾",
            EntryKind::Dir => "▸",
            EntryKind::File => " ",
        };
        let icon = match row.kind {
            EntryKind::Dir => ui::icons::folder_icon(row.expanded),
            EntryKind::File => ui::icons::file_icon(&row.path),
        };
        let indent = "│ ".repeat(row.depth);
        let name = row
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| row.path.display().to_string());
        let label = self.labels.as_ref().and_then(|labels| {
            labels
                .iter()
                .find(|(_, label_index)| *label_index == index)
                .map(|(label, _)| {
                    if self
                        .label_prefix
                        .is_some_and(|prefix| !label.starts_with(prefix))
                    {
                        "  "
                    } else {
                        label.as_str()
                    }
                })
        });
        let label_prefix = label.map(|label| format!("{label} "));
        let mark = if self.marked.contains(&row.path) {
            "● "
        } else {
            ""
        };
        let mut full = String::new();
        if let Some(label) = &label_prefix {
            full.push_str(label);
        }
        full.push_str(&indent);
        full.push_str(mark);
        full.push_str(marker);
        full.push(' ');
        full.push_str(icon);
        full.push(' ');
        full.push_str(&name);
        RowText {
            full,
            label_prefix,
            indent,
            mark: mark.to_string(),
            marker,
            icon,
            name,
        }
    }

    fn max_visible_width(&self, height: usize) -> usize {
        self.rows
            .iter()
            .skip(self.scroll)
            .take(height)
            .enumerate()
            .map(|(offset, row)| self.row_text(row, self.scroll + offset).width())
            .max()
            .unwrap_or(0)
    }

    fn clamp_horizontal_scroll(&mut self, height: usize) {
        // Allow panning up to the full width of the widest visible row. This
        // keeps `<`/`>` useful even when every visible row fits inside the
        // sidebar, while still preventing scrolling past the content.
        self.horizontal_scroll = self.horizontal_scroll.min(self.max_visible_width(height));
    }

    pub fn render(&mut self, area: Rect, surface: &mut Surface, editor: &Editor, focused: bool) {
        self.cursor_pos = None;
        self.poll_search_index();
        let theme = &editor.theme;
        let title = if focused {
            theme
                .try_get_exact("ui.sidebar.title.focused")
                .or_else(|| theme.try_get_exact("ui.sidebar.title"))
                .or_else(|| theme.try_get_exact("ui.text"))
                .unwrap_or_default()
                .add_modifier(Modifier::BOLD)
        } else {
            theme
                .try_get_exact("ui.sidebar.title")
                .or_else(|| theme.try_get_exact("ui.text"))
                .unwrap_or_default()
        };
        let directory = theme
            .try_get_exact("ui.tree.directory")
            .or_else(|| theme.try_get_exact("ui.text.directory"))
            .unwrap_or_default();
        let text_style = theme.try_get_exact("ui.text").unwrap_or_default();
        let muted = theme
            .try_get_exact("ui.linenr")
            .or_else(|| theme.try_get_exact("ui.text.inactive"))
            .unwrap_or_default();
        let header_bg = theme
            .try_get_exact("ui.tree.header")
            .or_else(|| theme.try_get_exact("ui.statusline"))
            .unwrap_or_default();
        let selected = theme
            .try_get_exact(if focused {
                "ui.tree.selected.focused"
            } else {
                "ui.tree.selected.unfocused"
            })
            .or_else(|| theme.try_get_exact("ui.tree.selected"))
            .or_else(|| theme.try_get_exact("ui.selection"))
            .unwrap_or_default();
        // Keep the selected row's text color stable when the tree loses focus:
        // only its background (from the unfocused selection style) changes.
        let menu = selected;

        if area.height == 0 {
            return;
        }

        let root_name = self
            .root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string());
        let folder_name = self
            .selected_row()
            .and_then(|row| row.path.parent())
            .and_then(|path| path.strip_prefix(&self.root).ok())
            .filter(|path| !path.as_os_str().is_empty())
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| root_name.clone());
        surface.clear_with(Rect::new(area.x, area.y, area.width, 1), header_bg);
        let inner_width = area.width.saturating_sub(1);
        surface.set_stringn(
            area.x.saturating_add(1),
            area.y,
            "EXPLORER",
            inner_width as usize,
            header_bg.patch(title),
        );
        let detail = if self.command_mode {
            "[commands]".to_string()
        } else {
            folder_name.clone()
        };
        let detail = format!(" {detail} ");
        let detail_width = detail.width() as u16;
        let title_width = "EXPLORER".width() as u16;
        if inner_width > title_width.saturating_add(detail_width).saturating_add(3) {
            surface.set_stringn(
                area.x + inner_width.saturating_sub(detail_width),
                area.y,
                &detail,
                detail_width as usize,
                header_bg.patch(muted),
            );
        }

        // Dedicated `/` search input beneath the project name. Plain typing no
        // longer filters; the query is only editable in search mode. Existing
        // results stay visible after moving focus to the code area.
        if area.height > 1 {
            let search_area = Rect::new(area.x, area.y + 1, area.width, 1);
            let search_bg = theme
                .try_get_exact("ui.sidebar.input")
                .unwrap_or_else(|| theme.get("ui.menu"));
            surface.clear_with(search_area, search_bg);
            let label = " / ";
            let label_width = label.width() as u16;
            let query_width = (area.width as usize).saturating_sub(label_width as usize);

            if self.command_mode {
                surface.set_stringn(
                    area.x,
                    search_area.y,
                    " Esc to close commands",
                    area.width as usize,
                    muted,
                );
            } else if !focused && self.filter.is_empty() {
                surface.set_stringn(
                    area.x,
                    search_area.y,
                    " Press <space> Left to select",
                    area.width as usize,
                    muted,
                );
            } else if !focused {
                surface.set_stringn(area.x, search_area.y, label, area.width as usize, muted);
                if query_width > 0 {
                    surface.set_stringn(
                        area.x + label_width,
                        search_area.y,
                        &self.filter,
                        query_width,
                        text_style,
                    );
                }
            } else if self.search_mode {
                surface.set_stringn(
                    area.x,
                    search_area.y,
                    label,
                    area.width as usize,
                    text_style,
                );
                if query_width > 0 {
                    let cursor_column = self.filter[..self.filter_cursor].width();
                    let offset = cursor_column.saturating_sub(query_width.saturating_sub(1));
                    if self.filter.is_empty() {
                        surface.set_stringn(
                            area.x + label_width,
                            search_area.y,
                            "type to search",
                            query_width,
                            muted,
                        );
                    } else {
                        let visible = skip_columns(&self.filter, offset);
                        surface.set_stringn(
                            area.x + label_width,
                            search_area.y,
                            visible,
                            query_width,
                            text_style,
                        );
                    }
                    let cursor_x =
                        area.x + label_width + cursor_column.saturating_sub(offset) as u16;
                    self.cursor_pos = Some(Position::new(
                        search_area.y as usize,
                        cursor_x.min(area.x + area.width - 1) as usize,
                    ));
                }
            } else if !self.filter.is_empty() {
                surface.set_stringn(
                    area.x,
                    search_area.y,
                    label,
                    area.width as usize,
                    text_style,
                );
                if query_width > 0 {
                    surface.set_stringn(
                        area.x + label_width,
                        search_area.y,
                        &self.filter,
                        query_width,
                        text_style,
                    );
                    let hint_x = label_width as usize + self.filter.width();
                    if hint_x < area.width as usize {
                        surface.set_stringn(
                            area.x + hint_x as u16,
                            search_area.y,
                            "  / edit · Esc clear",
                            area.width as usize - hint_x,
                            muted,
                        );
                    }
                }
            } else {
                surface.set_stringn(
                    area.x,
                    search_area.y,
                    " Search files…  <space> actions",
                    area.width as usize,
                    muted,
                );
            }
        }

        let height = area.height.saturating_sub(2) as usize;
        if height == 0 {
            return;
        }
        self.viewport_height = height;
        if self.rows.is_empty() && self.search_pending && !self.filter.is_empty() {
            surface.set_stringn(
                area.x,
                area.y + 2,
                "Searching…",
                area.width as usize,
                theme
                    .try_get_exact("ui.text.inactive")
                    .or_else(|| theme.try_get_exact("ui.linenr"))
                    .unwrap_or_default(),
            );
            return;
        }
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + height {
            self.scroll = self.cursor + 1 - height;
        }

        self.overflow_hint = None;
        let content_width = area.width as usize;
        self.clamp_horizontal_scroll(height);
        for (offset, row) in self.rows.iter().skip(self.scroll).take(height).enumerate() {
            let index = self.scroll + offset;
            let row_text = self.row_text(row, index);
            let selected_row = index == self.cursor;
            // Keep the selected row visible even when the editor owns focus,
            // so it is clear which file is currently open.
            let mut style = if selected_row {
                menu.patch(text_style)
            } else if row.kind == EntryKind::Dir {
                directory
            } else {
                text_style
            };
            let dirty = self.git_status.contains_key(&row.path);
            if dirty {
                style = style.patch(dirty_style(theme));
            }
            if !dirty && self.ignored_paths.contains(&row.path) {
                style = style.patch(theme.get("ui.tree.ignored"));
            }

            let content_x = area.x;
            let full_width = row_text.width();
            if selected_row && full_width > content_width {
                self.overflow_hint = Some(
                    row.path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| row.path.display().to_string()),
                );
            }
            let y = area.y + 2 + offset as u16;
            if selected_row {
                let mut highlight = Style::default();
                highlight.bg = menu.bg;
                surface.set_style(Rect::new(area.x, y, area.width, 1), highlight);
            }
            if self.horizontal_scroll == 0 {
                // Draw the hierarchy guides, muted chevrons, and colored icons
                // as separate segments while preserving the selection background.
                let guide_style = style.patch(
                    theme
                        .try_get_exact("ui.tree.indent")
                        .or_else(|| theme.try_get_exact("ui.virtual.indent-guide"))
                        .or_else(|| theme.try_get_exact("ui.linenr"))
                        .unwrap_or_default(),
                );
                let marker_style = style.patch(
                    theme
                        .try_get_exact("ui.tree.marker")
                        .or_else(|| theme.try_get_exact("ui.linenr"))
                        .unwrap_or_default(),
                );
                let icon_style = match row.kind {
                    EntryKind::Dir => style.patch(
                        theme
                            .try_get_exact("ui.tree.folder")
                            .or_else(|| theme.try_get_exact("ui.tree.directory"))
                            .unwrap_or_default(),
                    ),
                    EntryKind::File => style.patch(ui::icons::file_icon_style(&row.path)),
                };
                let mut x = content_x;
                let mut draw = |text: &str, style: Style| {
                    if x >= area.right() {
                        return;
                    }
                    let remaining = content_width.saturating_sub((x - content_x) as usize);
                    x = surface.set_stringn(x, y, text, remaining, style).0;
                };
                if let Some(label) = &row_text.label_prefix {
                    draw(label, style);
                }
                if !row_text.indent.is_empty() {
                    draw(&row_text.indent, guide_style);
                }
                if !row_text.mark.is_empty() {
                    draw(&row_text.mark, style);
                }
                if row_text.marker == " " {
                    draw(" ", style);
                } else {
                    draw(row_text.marker, marker_style);
                }
                draw(" ", style);
                draw(row_text.icon, icon_style);
                draw(" ", style);
                draw(&row_text.name, style);
            } else {
                let visible = skip_columns(row_text.full(), self.horizontal_scroll);
                // `set_stringn` is essential here: writing an overlong row with
                // `set_string` spills the remaining cells into the editor pane.
                surface.set_stringn(content_x, y, visible, content_width, style);
            }
        }
    }

    pub fn selected_path(&self) -> Option<&Path> {
        self.selected_row().map(|row| row.path.as_path())
    }

    pub fn set_filter(&mut self, filter: String, editor: &mut Editor) {
        self.filter_cursor = filter.len();
        self.filter = filter.clone();
        editor.sidebar.tree_filter = filter;
        self.rebuild_from_editor(editor);
    }

    fn remember_for_paste(&mut self, cx: &mut commands::Context, cut: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        self.clipboard = Some(FileClipboard {
            paths: paths.clone(),
            cut,
        });
        cx.editor.set_status(format!(
            "{} {} item(s)",
            if cut { "cut" } else { "copied" },
            paths.len()
        ));
    }

    fn paste_clipboard(&mut self, cx: &mut commands::Context) {
        let Some(clipboard) = self.clipboard.clone() else {
            cx.editor.set_error("file clipboard is empty");
            return;
        };
        let target_dir = self.target_parent();
        let conflicts: Vec<PathBuf> = clipboard
            .paths
            .iter()
            .filter_map(|source| {
                let name = source.file_name()?;
                let destination = target_dir.join(name);
                (destination != *source && destination.exists()).then_some(destination)
            })
            .collect();

        if conflicts.is_empty() {
            paste_paths(cx.editor, &clipboard, &target_dir, false, &self.undo_log);
            if clipboard.cut {
                self.clipboard = None;
            }
            self.rebuild_from_editor(cx.editor);
            return;
        }

        let undo_log = self.undo_log.clone();
        let count = conflicts.len();
        let select = Select::new(
            format!("Overwrite {count} existing item(s)?"),
            [DeleteChoice::No, DeleteChoice::Yes],
            (),
            move |editor, choice, event| {
                if event != crate::ui::PromptEvent::Validate {
                    return;
                }
                paste_paths(
                    editor,
                    &clipboard,
                    &target_dir,
                    *choice == DeleteChoice::Yes,
                    &undo_log,
                );
            },
        );
        cx.push_layer(Box::new(select));
    }

    /// Expand all ancestors of `path` below `root`, rebuild, and select it.
    pub fn reveal(
        &mut self,
        editor: &Editor,
        expanded: &mut HashSet<PathBuf>,
        path: &Path,
    ) -> bool {
        if !path.starts_with(&self.root) {
            return false;
        }
        let mut ancestor = path.parent();
        while let Some(parent) = ancestor {
            if parent == self.root || !parent.starts_with(&self.root) {
                break;
            }
            expanded.insert(parent.to_path_buf());
            ancestor = parent.parent();
        }
        let state = SidebarState {
            expanded: expanded.clone(),
            ..SidebarState::default()
        };
        self.rebuild(editor, &state);
        self.select_path(path)
    }

    fn start_jump_labels(&mut self, cx: &mut commands::Context) {
        let alphabet = cx.editor.config().jump_label_alphabet.clone();
        if alphabet.len() < 2 {
            return;
        }
        let limit = alphabet.len() * alphabet.len();
        let mut labels = Vec::new();
        for (index, _row) in self.rows.iter().enumerate().take(limit) {
            let first = alphabet[index / alphabet.len()];
            let second = alphabet[index % alphabet.len()];
            labels.push((format!("{first}{second}"), index));
        }
        self.labels = Some(labels);
        self.label_prefix = None;
    }

    fn handle_label_key(&mut self, key: KeyEvent) -> bool {
        let some_labels = self
            .labels
            .as_ref()
            .is_some_and(|labels| !labels.is_empty());
        if !some_labels {
            self.labels = None;
            self.label_prefix = None;
            return true;
        }
        match key.code {
            KeyCode::Esc => {
                self.labels = None;
                self.label_prefix = None;
            }
            KeyCode::Char(c) => {
                if let Some(prefix) = self.label_prefix.take() {
                    let target = self.labels.as_ref().and_then(|labels| {
                        labels
                            .iter()
                            .find(|(label, _)| {
                                let mut chars = label.chars();
                                chars.next() == Some(prefix) && chars.next() == Some(c)
                            })
                            .map(|(_, index)| *index)
                    });
                    if let Some(index) = target {
                        self.cursor = index;
                    }
                    self.labels = None;
                } else if self
                    .labels
                    .as_ref()
                    .is_some_and(|labels| labels.iter().any(|(label, _)| label.starts_with(c)))
                {
                    self.label_prefix = Some(c);
                } else {
                    self.labels = None;
                }
            }
            _ => {
                self.labels = None;
                self.label_prefix = None;
            }
        }
        true
    }

    fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.cursor)
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        if !self.marked.is_empty() {
            let mut paths: Vec<_> = self.marked.iter().cloned().collect();
            paths.sort();
            paths
        } else {
            self.selected_row()
                .map(|row| vec![row.path.clone()])
                .unwrap_or_default()
        }
    }

    fn toggle_mark(&mut self, cx: &mut commands::Context) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if !self.marked.insert(row.path.clone()) {
            self.marked.remove(&row.path);
        }
        if !self.rows.is_empty() {
            self.cursor = (self.cursor + 1).min(self.rows.len() - 1);
        }
        cx.editor
            .set_status(format!("{} marked", self.marked.len()));
        self.sync_selection(cx);
    }

    fn clear_marks(&mut self, cx: &mut commands::Context) {
        self.marked.clear();
        cx.editor.set_status("cleared marks");
        cx.editor.needs_redraw = true;
    }

    fn undo_last(&mut self, cx: &mut commands::Context) {
        let Some(undo) = self.undo_log.lock().unwrap().pop() else {
            cx.editor.set_status("nothing to undo");
            return;
        };
        let result: io::Result<()> = (|| {
            match undo {
                FsUndo::Created(paths) => {
                    for path in paths.iter().rev() {
                        if path.is_dir() {
                            std::fs::remove_dir_all(path)?;
                        } else {
                            std::fs::remove_file(path)?;
                        }
                    }
                }
                FsUndo::Moved(pairs) => {
                    for (old, new) in pairs.iter().rev() {
                        if let Some(parent) = old.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        move_recursively(new, old)?;
                        move_open_documents(cx.editor, new, old);
                    }
                }
                FsUndo::Copied(paths) => {
                    for path in paths.iter().rev() {
                        if path.is_dir() {
                            std::fs::remove_dir_all(path)?;
                        } else {
                            std::fs::remove_file(path)?;
                        }
                    }
                }
                FsUndo::Trashed(pairs) => {
                    for (original, trashed) in pairs.iter().rev() {
                        if let Some(parent) = original.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        move_recursively(trashed, original)?;
                    }
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                cx.editor.sidebar.refresh_epoch = cx.editor.sidebar.refresh_epoch.wrapping_add(1);
                cx.editor.set_status("undid filesystem operation");
                self.rebuild_from_editor(cx.editor);
            }
            Err(err) => cx.editor.set_error(format!("undo failed: {err}")),
        }
    }

    fn target_parent(&self) -> PathBuf {
        match self.selected_row() {
            Some(row) if row.kind == EntryKind::Dir => row.path.clone(),
            Some(row) => row
                .path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| self.root.clone()),
            None => self.root.clone(),
        }
    }

    fn mark_changed(editor: &mut Editor, path: &Path) {
        Self::mark_changed_select(editor, path, Some(path.to_path_buf()));
    }

    fn mark_changed_select(editor: &mut Editor, path: &Path, selected: Option<PathBuf>) {
        if let Some(parent) = path.parent() {
            editor.sidebar.refresh_dirs.insert(parent.to_path_buf());
        }
        editor.sidebar.refresh_epoch = editor.sidebar.refresh_epoch.wrapping_add(1);
        editor.sidebar.selected = selected;
        editor.session_dirty = true;
        editor.needs_redraw = true;
    }

    fn create(&mut self, cx: &mut commands::Context, directory: bool) {
        let parent = self.target_parent();
        let label = if directory {
            "New directory:"
        } else {
            "New file:"
        };
        let undo_log = self.undo_log.clone();
        ui::prompt(
            cx,
            label.into(),
            None,
            |_editor, _input| Vec::new(),
            move |cx, input, event| {
                if event != crate::ui::PromptEvent::Validate {
                    return;
                }
                let name = input.trim();
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.contains('/')
                    || name.contains('\\')
                {
                    cx.editor.set_error("invalid name");
                    return;
                }
                let path = parent.join(name);
                let result = if directory {
                    std::fs::create_dir(&path)
                } else {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .map(|_| ())
                };
                match result {
                    Ok(()) => {
                        undo_log
                            .lock()
                            .unwrap()
                            .push(FsUndo::Created(vec![path.clone()]));
                        Self::mark_changed(cx.editor, &path);
                        cx.editor.set_status(format!(
                            "created {}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                        if !directory {
                            if let Err(err) = cx.editor.open(&path, Action::Replace) {
                                cx.editor.set_error(err.to_string());
                            }
                        }
                    }
                    Err(err) => cx.editor.set_error(format!("failed to create: {err}")),
                }
            },
        );
    }

    fn rename(&mut self, cx: &mut commands::Context) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        let old = row.path;
        let name = old
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let parent = old
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.clone());
        let undo_log = self.undo_log.clone();
        ui::prompt_with_input(
            cx,
            "Rename:".into(),
            name,
            None,
            |_editor, _input| Vec::new(),
            move |cx, input, event| {
                if event != crate::ui::PromptEvent::Validate {
                    return;
                }
                let name = input.trim();
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.contains('/')
                    || name.contains('\\')
                {
                    cx.editor.set_error("invalid name");
                    return;
                }
                let new_path = parent.join(name);
                if new_path.exists() {
                    cx.editor
                        .set_error(format!("{} already exists", new_path.display()));
                    return;
                }
                let modified_affected = cx.editor.documents().any(|doc| {
                    doc.path()
                        .is_some_and(|path| path.starts_with(&old) && doc.is_modified())
                });
                if modified_affected {
                    cx.editor
                        .set_error("refusing to rename a file with unsaved changes");
                    return;
                }
                let affected: Vec<_> = cx
                    .editor
                    .documents()
                    .filter_map(|doc| {
                        let path = doc.path()?;
                        let relative = path.strip_prefix(&old).ok()?;
                        Some((doc.id(), new_path.join(relative)))
                    })
                    .collect();
                match std::fs::rename(&old, &new_path) {
                    Ok(()) => {
                        for (doc_id, path) in affected {
                            cx.editor.set_doc_path(doc_id, &path);
                        }
                        undo_log
                            .lock()
                            .unwrap()
                            .push(FsUndo::Moved(vec![(old.clone(), new_path.clone())]));
                        Self::mark_changed(cx.editor, &new_path);
                        cx.editor.set_status(format!("renamed to {}", name));
                    }
                    Err(err) => cx.editor.set_error(format!("failed to rename: {err}")),
                }
            },
        );
    }

    pub fn delete(&mut self, cx: &mut commands::Context) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        if paths.iter().any(|path| path == &self.root) {
            cx.editor.set_error("refusing to delete the workspace root");
            return;
        }
        let modified_open = cx.editor.documents().any(|doc| {
            doc.path().is_some_and(|doc_path| {
                paths.iter().any(|path| doc_path.starts_with(path)) && doc.is_modified()
            })
        });
        if modified_open {
            cx.editor
                .set_error("refusing to delete a file with unsaved changes");
            return;
        }

        let open_docs: Vec<_> = cx
            .editor
            .documents()
            .filter_map(|doc| {
                let doc_path = doc.path()?;
                paths
                    .iter()
                    .any(|path| doc_path.starts_with(path))
                    .then(|| doc.id())
            })
            .collect();
        let count = paths.len();
        let undo_log = self.undo_log.clone();
        let select = Select::new(
            format!("Delete {count} item(s)? (moved to trash; u undoes)"),
            [DeleteChoice::No, DeleteChoice::Yes],
            (),
            move |editor, choice, event| {
                if event != crate::ui::PromptEvent::Validate || *choice != DeleteChoice::Yes {
                    return;
                }
                let trash = trash_dir();
                if let Err(err) = std::fs::create_dir_all(&trash) {
                    editor.set_error(format!("failed to create trash: {err}"));
                    return;
                }
                let mut trashed = Vec::new();
                let mut failed = 0;
                for path in &paths {
                    let Some(name) = path.file_name() else {
                        continue;
                    };
                    let mut destination = trash.join(name);
                    let mut counter = 1;
                    while destination.exists() {
                        destination = trash.join(format!("{}.{counter}", name.to_string_lossy()));
                        counter += 1;
                    }
                    match move_recursively(path, &destination) {
                        Ok(()) => trashed.push((path.clone(), destination)),
                        Err(_) => failed += 1,
                    }
                }
                for doc_id in &open_docs {
                    let _ = editor.close_document(*doc_id, false);
                }
                if !trashed.is_empty() {
                    undo_log
                        .lock()
                        .unwrap()
                        .push(FsUndo::Trashed(trashed.clone()));
                }
                let last = trashed.last().map(|(path, _)| path.clone());
                if let Some(last) = last {
                    FileTree::mark_changed_select(editor, &last, None);
                } else {
                    editor.sidebar.refresh_epoch = editor.sidebar.refresh_epoch.wrapping_add(1);
                }
                editor.sidebar.reveal_current = true;
                editor.set_status(if failed == 0 {
                    format!("moved {count} item(s) to trash (u to undo)")
                } else {
                    format!("moved {} item(s) to trash; {failed} failed", count - failed)
                });
            },
        );
        cx.push_layer(Box::new(select));
    }

    fn copy_path(&mut self, cx: &mut commands::Context, relative: bool) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        let text = if relative {
            helix_stdx::path::get_relative_path(row.path)
                .to_string_lossy()
                .into_owned()
        } else {
            row.path.to_string_lossy().into_owned()
        };
        match cx.editor.registers.write('+', vec![text.clone()]) {
            Ok(()) => cx.editor.set_status(format!("copied {text}")),
            Err(err) => cx.editor.set_error(format!("failed to copy path: {err}")),
        }
    }

    pub fn select_path(&mut self, path: &Path) -> bool {
        if let Some(index) = self.rows.iter().position(|row| row.path == path) {
            self.cursor = index;
            true
        } else {
            false
        }
    }

    pub fn select_screen_row(&mut self, row: usize) -> bool {
        if row >= self.viewport_height {
            return false;
        }
        let index = self.scroll.saturating_add(row);
        if index < self.rows.len() {
            self.cursor = index;
            true
        } else {
            false
        }
    }

    fn rebuild_from_editor(&mut self, editor: &mut Editor) {
        let state = editor.sidebar.clone();
        self.rebuild(editor, &state);
    }

    fn open_selected(&mut self, cx: &mut commands::Context, action: Action) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        match row.kind {
            EntryKind::Dir => {
                self.toggle_expand(cx);
            }
            EntryKind::File => {
                if let Err(err) = cx.editor.open(&row.path, action) {
                    cx.editor.set_error(err.to_string());
                } else {
                    self.search_mode = false;
                    cx.editor.sidebar.tree_search_active = false;
                    cx.editor.sidebar.focus = SidebarFocus::Editor;
                    cx.editor.sidebar.selected = Some(row.path);
                }
            }
        }
    }

    fn toggle_expand(&mut self, cx: &mut commands::Context) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if row.kind != EntryKind::Dir {
            return;
        }
        let path = row.path;
        if cx.editor.sidebar.expanded.contains(&path) {
            cx.editor.sidebar.expanded.remove(&path);
        } else {
            cx.editor.sidebar.expanded.insert(path.clone());
        }
        self.rebuild_from_editor(cx.editor);
        self.select_path(&path);
    }

    fn collapse_or_parent(&mut self, cx: &mut commands::Context) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if row.kind == EntryKind::Dir && row.expanded {
            cx.editor.sidebar.expanded.remove(&row.path);
            self.rebuild_from_editor(cx.editor);
            self.select_path(&row.path);
        } else if row.depth > 0 {
            let target_depth = row.depth - 1;
            self.cursor = self.rows[..self.cursor]
                .iter()
                .rposition(|candidate| candidate.depth == target_depth)
                .unwrap_or(0);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, cx: &mut commands::Context) -> bool {
        if self.labels.is_some() {
            let handled = self.handle_label_key(key);
            self.sync_selection(cx);
            return handled;
        }

        if self.command_mode {
            return self.handle_command_key(key, cx);
        }

        // While editing, route Ctrl/Alt editing chords into the search field.
        // `<C-w>` remains available to the global window keymap so users can
        // move between tree and code without cancelling search.
        if self.search_mode
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Up | KeyCode::Down)
            {
                let lines = cx.editor.config().scroll_lines.unsigned_abs().max(1);
                if key.code == KeyCode::Down {
                    if !self.rows.is_empty() {
                        self.cursor = (self.cursor + lines).min(self.rows.len() - 1);
                    }
                } else {
                    self.cursor = self.cursor.saturating_sub(lines);
                }
                self.sync_selection(cx);
                return true;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('w') {
                self.g_pending = false;
                return false;
            }
            if (key.modifiers.contains(KeyModifiers::ALT)
                || key.modifiers.contains(KeyModifiers::SUPER))
                && matches!(key.code, KeyCode::Backspace | KeyCode::Delete)
            {
                self.set_query(String::new(), cx);
                return true;
            }
            return self.handle_search_key(key, cx);
        }

        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Up | KeyCode::Down)
            {
                let lines = cx.editor.config().scroll_lines.unsigned_abs().max(1);
                if key.code == KeyCode::Down {
                    if !self.rows.is_empty() {
                        self.cursor = (self.cursor + lines).min(self.rows.len() - 1);
                    }
                } else {
                    self.cursor = self.cursor.saturating_sub(lines);
                }
                self.sync_selection(cx);
                return true;
            }
            self.g_pending = false;
            return false;
        }

        if self.g_pending {
            self.g_pending = false;
            match key.code {
                KeyCode::Char('w') => {
                    self.start_jump_labels(cx);
                    return true;
                }
                KeyCode::Char('g') => {
                    self.cursor = 0;
                    self.sync_selection(cx);
                    return true;
                }
                _ => {}
            }
        }

        if self.search_mode {
            return self.handle_search_key(key, cx);
        }

        match key.code {
            KeyCode::Char(' ') => {
                self.enter_command_mode(cx);
                true
            }
            KeyCode::Char('/') => {
                self.enter_search(cx);
                true
            }
            KeyCode::Char(':') => false,
            KeyCode::Char('g') => {
                self.g_pending = true;
                true
            }
            KeyCode::Char('G') => {
                self.cursor = self.rows.len().saturating_sub(1);
                self.sync_selection(cx);
                true
            }
            KeyCode::Char('j') => {
                if !self.rows.is_empty() {
                    self.cursor = (self.cursor + 1).min(self.rows.len() - 1);
                }
                self.sync_selection(cx);
                true
            }
            KeyCode::Char('k') => {
                self.cursor = self.cursor.saturating_sub(1);
                self.sync_selection(cx);
                true
            }
            KeyCode::Char('J') => {
                self.cursor = (self.cursor + 10).min(self.rows.len().saturating_sub(1));
                self.sync_selection(cx);
                true
            }
            KeyCode::Char('K') => {
                self.cursor = self.cursor.saturating_sub(10);
                self.sync_selection(cx);
                true
            }
            KeyCode::Down => {
                if !self.rows.is_empty() {
                    self.cursor = (self.cursor + 1).min(self.rows.len() - 1);
                }
                self.sync_selection(cx);
                true
            }
            KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                self.sync_selection(cx);
                true
            }
            KeyCode::Right => {
                if let Some(row) = self.selected_row().cloned() {
                    if row.kind == EntryKind::Dir && !row.expanded {
                        self.toggle_expand(cx);
                    } else {
                        self.open_selected(cx, Action::Replace);
                    }
                }
                self.sync_selection(cx);
                true
            }
            KeyCode::Left => {
                self.collapse_or_parent(cx);
                self.sync_selection(cx);
                true
            }
            KeyCode::Char('<') => {
                self.horizontal_scroll = self.horizontal_scroll.saturating_sub(4);
                true
            }
            KeyCode::Char('>') => {
                self.horizontal_scroll = self.horizontal_scroll.saturating_add(4);
                true
            }
            KeyCode::Enter => {
                self.open_selected(cx, Action::Replace);
                self.sync_selection(cx);
                true
            }
            KeyCode::Tab => {
                if self
                    .selected_row()
                    .is_some_and(|row| row.kind == EntryKind::File)
                {
                    self.open_selected(cx, Action::Replace);
                } else {
                    self.focus_editor(cx);
                }
                self.sync_selection(cx);
                true
            }
            KeyCode::Esc => {
                if self.search_mode || !self.filter.is_empty() {
                    self.cancel_search(cx);
                } else {
                    self.focus_editor(cx);
                }
                true
            }
            _ => true,
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent, cx: &mut commands::Context) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Down if control => {
                let lines = cx.editor.config().scroll_lines.unsigned_abs().max(1);
                if !self.rows.is_empty() {
                    self.cursor = (self.cursor + lines).min(self.rows.len() - 1);
                }
                self.sync_selection(cx);
            }
            KeyCode::Up if control => {
                let lines = cx.editor.config().scroll_lines.unsigned_abs().max(1);
                self.cursor = self.cursor.saturating_sub(lines);
                self.sync_selection(cx);
            }
            KeyCode::Down => {
                if !self.rows.is_empty() {
                    self.cursor = (self.cursor + 1).min(self.rows.len() - 1);
                }
                self.sync_selection(cx);
            }
            KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                self.sync_selection(cx);
            }
            KeyCode::Backspace if control || alt => self.delete_filter_word_backward(cx),
            KeyCode::Backspace => self.delete_filter_char_backward(cx),
            KeyCode::Delete if control || alt => self.delete_filter_word_forward(cx),
            KeyCode::Delete => self.delete_filter_char_forward(cx),
            KeyCode::Left if control || alt => {
                self.move_filter_word_backward();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Right if control || alt => {
                self.move_filter_word_forward();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Left => {
                self.move_filter_char_backward();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Right => {
                self.move_filter_char_forward();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Home => {
                self.filter_cursor = 0;
                cx.editor.needs_redraw = true;
            }
            KeyCode::End => {
                self.filter_cursor = self.filter.len();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Char('a') if control => {
                self.filter_cursor = 0;
                cx.editor.needs_redraw = true;
            }
            KeyCode::Char('e') if control => {
                self.filter_cursor = self.filter.len();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Char('b') if control || alt => {
                self.move_filter_word_backward();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Char('f') if control || alt => {
                self.move_filter_word_forward();
                cx.editor.needs_redraw = true;
            }
            KeyCode::Char('d') if alt => self.delete_filter_word_forward(cx),
            KeyCode::Char('u') if control => {
                self.filter.replace_range(..self.filter_cursor, "");
                self.filter_cursor = 0;
                let query = self.filter.clone();
                self.set_query(query, cx);
            }
            KeyCode::Char('k') if control => {
                self.filter.replace_range(self.filter_cursor.., "");
                let query = self.filter.clone();
                self.set_query(query, cx);
            }
            KeyCode::Char(c) if !control && !alt => {
                self.filter.insert(self.filter_cursor, c);
                self.filter_cursor += c.len_utf8();
                let query = self.filter.clone();
                self.set_query(query, cx);
            }
            KeyCode::Enter => self.finish_search(cx),
            KeyCode::Esc => self.cancel_search(cx),
            _ => {}
        }

        true
    }

    pub fn cursor(&self, editor: &Editor) -> Option<(Position, CursorKind)> {
        if !self.search_mode {
            return None;
        }
        self.cursor_pos
            .map(|pos| (pos, editor.config().cursor_shape.from_mode(Mode::Insert)))
    }

    pub fn wants_command_line(&self) -> bool {
        self.labels.is_none() && !self.command_mode && !self.search_mode
    }

    fn enter_search(&mut self, cx: &mut commands::Context) {
        self.search_mode = true;
        self.filter_cursor = self.filter.len();
        cx.editor.sidebar.tree_search_active = true;
        cx.editor.needs_redraw = true;
    }

    fn finish_search(&mut self, cx: &mut commands::Context) {
        self.search_mode = false;
        self.g_pending = false;
        cx.editor.sidebar.tree_search_active = false;
        cx.editor.needs_redraw = true;
    }

    fn cancel_search(&mut self, cx: &mut commands::Context) {
        self.search_mode = false;
        self.g_pending = false;
        cx.editor.sidebar.tree_search_active = false;
        self.set_query(String::new(), cx);
    }

    fn focus_editor(&mut self, cx: &mut commands::Context) {
        self.search_mode = false;
        self.g_pending = false;
        cx.editor.sidebar.tree_search_active = false;
        cx.editor.sidebar.focus = SidebarFocus::Editor;
        cx.editor.needs_redraw = true;
    }

    fn set_query(&mut self, query: String, cx: &mut commands::Context) {
        self.filter = query;
        self.filter_cursor = self.filter_cursor.min(self.filter.len());
        while self.filter_cursor > 0 && !self.filter.is_char_boundary(self.filter_cursor) {
            self.filter_cursor -= 1;
        }
        cx.editor.sidebar.tree_filter = self.filter.clone();
        self.cursor = 0;
        self.rebuild_from_editor(cx.editor);
        self.sync_selection(cx);
    }

    fn filter_char_position(&self) -> usize {
        self.filter
            .char_indices()
            .position(|(index, _)| index == self.filter_cursor)
            .unwrap_or_else(|| self.filter.chars().count())
    }

    fn move_filter_char_backward(&mut self) {
        let mut position = self.filter_cursor;
        while position > 0 {
            position -= 1;
            if self.filter.is_char_boundary(position) {
                self.filter_cursor = position;
                return;
            }
        }
        self.filter_cursor = 0;
    }

    fn move_filter_char_forward(&mut self) {
        let mut position = self.filter_cursor;
        while position < self.filter.len() {
            position += 1;
            if self.filter.is_char_boundary(position) {
                self.filter_cursor = position;
                return;
            }
        }
        self.filter_cursor = self.filter.len();
    }

    fn move_filter_word_backward(&mut self) {
        let chars: Vec<(usize, char)> = self.filter.char_indices().collect();
        if chars.is_empty() {
            self.filter_cursor = 0;
            return;
        }
        let mut position = self.filter_char_position();
        if position == 0 {
            return;
        }
        while position > 0 && is_search_word_sep(chars[position - 1].1) {
            position -= 1;
        }
        while position > 0 && !is_search_word_sep(chars[position - 1].1) {
            position -= 1;
        }
        self.filter_cursor = chars[position].0;
    }

    fn move_filter_word_forward(&mut self) {
        let chars: Vec<(usize, char)> = self.filter.char_indices().collect();
        if chars.is_empty() {
            self.filter_cursor = 0;
            return;
        }
        let mut position = self.filter_char_position();
        while position < chars.len() && !is_search_word_sep(chars[position].1) {
            position += 1;
        }
        while position < chars.len() && is_search_word_sep(chars[position].1) {
            position += 1;
        }
        self.filter_cursor = chars
            .get(position)
            .map(|(index, _)| *index)
            .unwrap_or(self.filter.len());
    }

    fn delete_filter_char_backward(&mut self, cx: &mut commands::Context) {
        let before = self.filter_cursor;
        self.move_filter_char_backward();
        self.filter.replace_range(self.filter_cursor..before, "");
        let query = self.filter.clone();
        self.set_query(query, cx);
    }

    fn delete_filter_char_forward(&mut self, cx: &mut commands::Context) {
        let before = self.filter_cursor;
        self.move_filter_char_forward();
        self.filter.replace_range(before..self.filter_cursor, "");
        self.filter_cursor = before;
        let query = self.filter.clone();
        self.set_query(query, cx);
    }

    fn delete_filter_word_backward(&mut self, cx: &mut commands::Context) {
        let before = self.filter_cursor;
        self.move_filter_word_backward();
        self.filter.replace_range(self.filter_cursor..before, "");
        let query = self.filter.clone();
        self.set_query(query, cx);
    }

    fn delete_filter_word_forward(&mut self, cx: &mut commands::Context) {
        let before = self.filter_cursor;
        self.move_filter_word_forward();
        self.filter.replace_range(before..self.filter_cursor, "");
        self.filter_cursor = before;
        let query = self.filter.clone();
        self.set_query(query, cx);
    }

    fn sync_selection(&mut self, cx: &mut commands::Context) {
        cx.editor.sidebar.selected = self.selected_row().map(|row| row.path.clone());
        cx.editor.needs_redraw = true;
    }

    fn enter_command_mode(&mut self, cx: &mut commands::Context) {
        self.command_mode = true;
        let body = [
            ("j, Down", "Move down"),
            ("k, Up", "Move up"),
            ("h, Left", "Collapse or go to parent"),
            ("l", "Expand or open"),
            ("Right", "Focus the editor"),
            ("g / G", "First / last row"),
            ("J / K", "Move ten rows"),
            ("Enter, o", "Open"),
            ("s / v", "Open in horizontal / vertical split"),
            ("a / A", "Create file / directory"),
            ("r", "Rename"),
            ("d", "Delete to trash (undo with u)"),
            ("t / V", "Mark item / clear marks"),
            ("c / m / p", "Copy / cut / paste"),
            ("u", "Undo filesystem operation"),
            ("y / Y", "Copy absolute / relative path"),
            ("x", "Close current buffer"),
            ("D", "Show dirty files only"),
            ("I", "Show / hide ignored files"),
            (".", "Reveal current buffer"),
            ("H / R", "Collapse all / refresh"),
            ("[ / ]", "Shrink / grow sidebar"),
            ("/", "Open global search"),
            ("b", "Hide sidebar"),
            (":", "Open command line"),
            ("q / Esc", "Return to editor / close commands"),
        ];
        cx.editor.autoinfo = Some(Info::new("Tree commands (Space)", &body));
        cx.editor.needs_redraw = true;
    }

    fn leave_command_mode(&mut self, cx: &mut commands::Context) {
        self.command_mode = false;
        cx.editor.autoinfo = None;
        cx.editor.needs_redraw = true;
    }

    fn handle_command_key(&mut self, key: KeyEvent, cx: &mut commands::Context) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.leave_command_mode(cx);
            return false;
        }

        match key.code {
            KeyCode::Esc => {
                self.leave_command_mode(cx);
                return true;
            }
            KeyCode::Char(':') => {
                self.leave_command_mode(cx);
                return false;
            }
            KeyCode::Char('q') => {
                self.leave_command_mode(cx);
                self.focus_editor(cx);
                return true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !self.rows.is_empty() {
                    self.cursor = (self.cursor + 1).min(self.rows.len() - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            KeyCode::Char('l') => {
                if let Some(row) = self.selected_row().cloned() {
                    if row.kind == EntryKind::Dir && !row.expanded {
                        self.toggle_expand(cx);
                    } else {
                        self.open_selected(cx, Action::Replace);
                    }
                }
            }
            KeyCode::Right => {
                self.leave_command_mode(cx);
                self.focus_editor(cx);
                return true;
            }
            KeyCode::Char('h') | KeyCode::Left => self.collapse_or_parent(cx),
            KeyCode::Enter | KeyCode::Char('o') => self.open_selected(cx, Action::Replace),
            KeyCode::Char('s') => self.open_selected(cx, Action::HorizontalSplit),
            KeyCode::Char('v') => self.open_selected(cx, Action::VerticalSplit),
            KeyCode::Char('a') => self.create(cx, false),
            KeyCode::Char('A') => self.create(cx, true),
            KeyCode::Char('r') => self.rename(cx),
            KeyCode::Char('d') => self.delete(cx),
            KeyCode::Char('c') => self.remember_for_paste(cx, false),
            KeyCode::Char('m') => self.remember_for_paste(cx, true),
            KeyCode::Char('p') => self.paste_clipboard(cx),
            KeyCode::Char('t') => self.toggle_mark(cx),
            KeyCode::Char('V') => self.clear_marks(cx),
            KeyCode::Char('u') => self.undo_last(cx),
            KeyCode::Char('I') => {
                self.show_ignored = !self.show_ignored;
                self.rebuild_from_editor(cx.editor);
                cx.editor.set_status(if self.show_ignored {
                    "Showing ignored files"
                } else {
                    "Hiding ignored files"
                });
            }
            KeyCode::Char('y') => self.copy_path(cx, false),
            KeyCode::Char('Y') => self.copy_path(cx, true),
            KeyCode::Char('D') => {
                self.dirty_only = !self.dirty_only;
                if self.dirty_only {
                    self.request_git_status(cx.editor);
                }
                self.rebuild_from_editor(cx.editor);
                cx.editor.set_status(if self.dirty_only {
                    "Showing dirty files only"
                } else {
                    "Showing all files"
                });
            }
            KeyCode::Char('x') => {
                self.leave_command_mode(cx);
                crate::commands::close_buffer(cx);
                return true;
            }
            KeyCode::Char('/') => {
                self.leave_command_mode(cx);
                cx.editor.sidebar.search_modal = true;
                cx.editor.sidebar.focus = SidebarFocus::Sidebar;
                // Reopen in results mode: typing starts only after `/`.
                cx.editor.sidebar.search_focus_query = true;
                return true;
            }
            KeyCode::Char('b') => {
                self.leave_command_mode(cx);
                cx.editor.sidebar.mode = helix_view::sidebar::SidebarMode::Hidden;
                cx.editor.sidebar.focus = SidebarFocus::Editor;
                cx.editor.save_ui_state();
                return true;
            }
            KeyCode::Char('g') => self.cursor = 0,
            KeyCode::Char('G') => {
                self.cursor = self.rows.len().saturating_sub(1);
            }
            KeyCode::Char('J') => {
                self.cursor = (self.cursor + 10).min(self.rows.len().saturating_sub(1));
            }
            KeyCode::Char('K') => {
                self.cursor = self.cursor.saturating_sub(10);
            }
            KeyCode::Char('H') => {
                cx.editor.sidebar.expanded.clear();
                self.rebuild_from_editor(cx.editor);
                self.cursor = 0;
            }
            KeyCode::Char('R') => {
                let state = cx.editor.sidebar.clone();
                self.refresh(cx.editor, &state);
            }
            KeyCode::Char('.') => {
                let current = {
                    let (view, doc) = helix_view::current_ref!(cx.editor);
                    let _ = view;
                    doc.path().map(ToOwned::to_owned)
                };
                if let Some(path) = current {
                    let mut ancestor = path.parent();
                    while let Some(parent) = ancestor {
                        if parent == self.root || !parent.starts_with(&self.root) {
                            break;
                        }
                        cx.editor.sidebar.expanded.insert(parent.to_path_buf());
                        ancestor = parent.parent();
                    }
                    self.rebuild_from_editor(cx.editor);
                    self.select_path(&path);
                    cx.editor.sidebar.selected = Some(path);
                }
            }
            KeyCode::Char('[') => {
                let config = cx.editor.config().sidebar;
                cx.editor.sidebar.width = cx
                    .editor
                    .sidebar
                    .width
                    .saturating_sub(2)
                    .max(config.min_width);
                cx.editor.save_ui_state();
            }
            KeyCode::Char(']') => {
                let config = cx.editor.config().sidebar;
                cx.editor.sidebar.width = (cx.editor.sidebar.width + 2).min(config.max_width);
                cx.editor.save_ui_state();
            }
            _ => {}
        }

        self.leave_command_mode(cx);
        self.sync_selection(cx);
        true
    }

    pub fn wheel_scroll(&mut self, kind: MouseEventKind, max_lines: usize) -> bool {
        let Some(delta) = ui::scroll::wheel_delta(kind, max_lines) else {
            return false;
        };
        let step = self
            .scroll_accel
            .step(delta.signum(), max_lines, Instant::now());
        if step == 0 {
            return false;
        }
        self.scroll_view(step);
        true
    }

    pub fn scroll_view(&mut self, delta: isize) {
        if self.rows.is_empty() || self.viewport_height == 0 {
            return;
        }
        self.scroll = super::super::scroll::scroll_offset(
            self.scroll,
            delta,
            self.rows.len(),
            self.viewport_height,
        );
        self.cursor = super::super::scroll::clamp_selection(
            self.cursor,
            self.scroll,
            self.rows.len(),
            self.viewport_height,
        );
    }

    fn clamp_scroll(&mut self) {
        if self.rows.is_empty() {
            self.cursor = 0;
            self.scroll = 0;
        } else {
            self.cursor = self.cursor.min(self.rows.len() - 1);
            self.scroll = self.scroll.min(self.cursor);
        }
    }
}

fn dirty_style(theme: &helix_view::theme::Theme) -> Style {
    theme
        .try_get_exact("ui.tree.dirty")
        .unwrap_or_else(|| theme.get("special"))
}

fn load_git_status(root: &Path, paths: &[PathBuf]) -> HashMap<PathBuf, GitFileStatus> {
    let mut statuses = HashMap::new();
    #[cfg(feature = "git")]
    {
        // `helix-vcs` opens the repository with reduced trust, so local
        // filter drivers and other executable git configuration are ignored.
        // Tree status is therefore safe in workspaces that have not been
        // granted the full Git trust required by diff providers.
        let _ = helix_vcs::for_each_changed_file_in(root, false, paths, |change| {
            let Ok(change) = change else {
                return true;
            };
            let path = change.path().to_path_buf();
            if !path.starts_with(root) {
                return true;
            }
            let status = match change {
                helix_vcs::FileChange::Untracked { .. } => GitFileStatus::Untracked,
                helix_vcs::FileChange::Modified { .. } => GitFileStatus::Modified,
                helix_vcs::FileChange::Conflict { .. } => GitFileStatus::Conflict,
                helix_vcs::FileChange::Deleted { .. } => GitFileStatus::Deleted,
                helix_vcs::FileChange::Renamed { .. } => GitFileStatus::Renamed,
            };
            insert_git_status(&mut statuses, root, path, status);
            true
        });
    }
    #[cfg(not(feature = "git"))]
    let _ = (root, paths);
    statuses
}

fn insert_git_status(
    statuses: &mut HashMap<PathBuf, GitFileStatus>,
    root: &Path,
    path: PathBuf,
    status: GitFileStatus,
) {
    statuses.insert(path.clone(), status);

    // Keep parent directories visible in the dirty-only view. Their style
    // uses the same accent as the dirty files they contain.
    let mut parent = path.parent();
    while let Some(dir) = parent {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        statuses.entry(dir.to_path_buf()).or_insert(status);
        parent = dir.parent();
    }
}

fn is_search_word_sep(c: char) -> bool {
    c == std::path::MAIN_SEPARATOR || c.is_whitespace()
}

/// Skip a number of terminal columns from the start of `text`, preserving
/// UTF-8 boundaries and wide characters.
fn skip_columns(text: &str, columns: usize) -> &str {
    let mut skipped = 0;
    for (index, ch) in text.char_indices() {
        if skipped >= columns {
            return &text[index..];
        }
        skipped += ch.width().unwrap_or(0);
    }
    ""
}

fn trash_dir() -> PathBuf {
    std::env::temp_dir().join(format!("helix-trash-{}", std::process::id()))
}

fn copy_recursively(source: &Path, destination: &Path) -> std::io::Result<()> {
    if destination.starts_with(source) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination is inside source",
        ));
    }
    let metadata = std::fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(std::fs::read_link(source)?, destination)?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            if source.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "cannot copy a directory symlink on this platform",
                ));
            }
            std::fs::copy(source, destination).map(|_| ())
        }
    } else if metadata.is_dir() {
        std::fs::create_dir_all(destination)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_recursively(&entry.path(), &destination.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(source, destination).map(|_| ())
    }
}

/// Move a path, falling back to copy + delete when `rename` crosses a device
/// or the filesystem does not support it.
fn move_recursively(source: &Path, destination: &Path) -> std::io::Result<()> {
    match std::fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_recursively(source, destination)?;
            let metadata = std::fs::symlink_metadata(source)?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                std::fs::remove_dir_all(source)
            } else {
                std::fs::remove_file(source)
            }
        }
    }
}

fn paste_paths(
    editor: &mut Editor,
    clipboard: &FileClipboard,
    target_dir: &Path,
    overwrite: bool,
    undo_log: &Arc<Mutex<Vec<FsUndo>>>,
) {
    let mut pasted = Vec::new();
    let mut moved = Vec::new();
    for source in &clipboard.paths {
        let Some(name) = source.file_name() else {
            continue;
        };
        let destination = target_dir.join(name);
        if destination == *source {
            continue;
        }
        if destination.starts_with(source) {
            editor.set_error(format!("cannot paste {} inside itself", source.display()));
            continue;
        }
        if destination.exists() {
            if !overwrite {
                editor.set_status(format!("skipped existing {}", destination.display()));
                continue;
            }
            let removed = if destination.is_dir() {
                std::fs::remove_dir_all(&destination)
            } else {
                std::fs::remove_file(&destination)
            };
            if let Err(err) = removed {
                editor.set_error(format!(
                    "failed to overwrite {}: {err}",
                    destination.display()
                ));
                continue;
            }
        }
        let result = if clipboard.cut {
            move_recursively(source, &destination).map(|_| {
                move_open_documents(editor, source, &destination);
                moved.push((source.clone(), destination.clone()));
            })
        } else {
            copy_recursively(source, &destination)
        };
        match result {
            Ok(()) => {
                FileTree::mark_changed(editor, &destination);
                pasted.push(destination);
            }
            Err(err) => editor.set_error(format!("failed to paste {}: {err}", source.display())),
        }
    }
    if !pasted.is_empty() {
        undo_log.lock().unwrap().push(if clipboard.cut {
            FsUndo::Moved(moved)
        } else {
            FsUndo::Copied(pasted.clone())
        });
        if let Some(last) = pasted.last() {
            editor.sidebar.selected = Some(last.clone());
        }
        editor.set_status(format!("pasted {} item(s)", pasted.len()));
    }
}

fn move_open_documents(editor: &mut Editor, old: &Path, new: &Path) {
    let affected: Vec<_> = editor
        .documents()
        .filter_map(|doc| {
            let path = doc.path()?;
            let relative = path.strip_prefix(old).ok()?;
            Some((doc.id(), new.join(relative)))
        })
        .collect();
    for (doc_id, path) in affected {
        editor.set_doc_path(doc_id, &path);
    }

    let expanded: Vec<_> = editor
        .sidebar
        .expanded
        .iter()
        .filter_map(|path| {
            path.strip_prefix(old)
                .ok()
                .map(|relative| (path.clone(), new.join(relative)))
        })
        .collect();
    for (old_path, new_path) in expanded {
        editor.sidebar.expanded.remove(&old_path);
        editor.sidebar.expanded.insert(new_path);
    }
    if let Some(selected) = editor.sidebar.selected.clone() {
        if let Ok(relative) = selected.strip_prefix(old) {
            editor.sidebar.selected = Some(new.join(relative));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeleteChoice {
    No,
    Yes,
}

impl Item for DeleteChoice {
    type Data = ();

    fn format(&self, _data: &Self::Data) -> tui::widgets::Row<'_> {
        match self {
            DeleteChoice::No => "No",
            DeleteChoice::Yes => "Yes",
        }
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list_dir(path: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
        let mut entries: Vec<_> = std::fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.path(), entry.path().is_dir()))
            })
            .collect::<io::Result<_>>()?;
        entries.sort_by(|(a, ad), (b, bd)| {
            (!ad, a.to_string_lossy().to_lowercase())
                .cmp(&(!bd, b.to_string_lossy().to_lowercase()))
        });
        Ok(entries)
    }

    #[test]
    fn lists_directories_first_and_respects_expansion() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("README.md"), "").unwrap();

        let mut tree = FileTree::new(dir.path().to_path_buf());
        let mut expanded = HashSet::new();
        tree.rebuild_with(dir.path(), &expanded, list_dir);
        assert_eq!(tree.rows[0].kind, EntryKind::Dir);
        assert_eq!(tree.rows[0].path.file_name().unwrap(), "src");
        assert_eq!(tree.rows[1].path.file_name().unwrap(), "README.md");

        expanded.insert(dir.path().join("src"));
        tree.rebuild_with(dir.path(), &expanded, list_dir);
        assert_eq!(tree.rows.len(), 3);
        assert_eq!(tree.rows[1].depth, 1);
        assert_eq!(tree.rows[1].path.file_name().unwrap(), "main.rs");
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    #[test]
    fn skip_columns_stays_on_utf8_boundaries() {
        assert_eq!(skip_columns("abcdef", 0), "abcdef");
        assert_eq!(skip_columns("abcdef", 4), "ef");
        assert_eq!(skip_columns("abcdef", 99), "");
        assert_eq!(skip_columns("a世b", 2), "b");
    }

    #[test]
    fn horizontal_scroll_uses_the_widest_visible_row() {
        let mut tree = FileTree::new(PathBuf::from("/repo"));
        tree.rows = vec![
            Row {
                path: PathBuf::from("/repo/short"),
                depth: 0,
                kind: EntryKind::File,
                expanded: false,
            },
            Row {
                path: PathBuf::from("/repo/a-very-long-file-name.rs"),
                depth: 0,
                kind: EntryKind::File,
                expanded: false,
            },
        ];

        let selected_width = tree.row_text(&tree.rows[0], 0).width();
        let max_width = tree.max_visible_width(2);
        assert!(max_width > selected_width);
        assert_eq!(max_width, tree.row_text(&tree.rows[1], 1).width());
    }

    #[test]
    fn horizontal_scroll_does_not_clamp_to_a_short_selected_row() {
        let mut tree = FileTree::new(PathBuf::from("/repo"));
        tree.rows = vec![
            Row {
                path: PathBuf::from("/repo/short"),
                depth: 0,
                kind: EntryKind::File,
                expanded: false,
            },
            Row {
                path: PathBuf::from("/repo/a-very-long-file-name.rs"),
                depth: 0,
                kind: EntryKind::File,
                expanded: false,
            },
        ];
        tree.horizontal_scroll = 4;

        tree.clamp_horizontal_scroll(2);

        assert_eq!(tree.horizontal_scroll, 4);
    }

    #[test]
    fn horizontal_scroll_never_exceeds_the_widest_visible_row() {
        let mut tree = FileTree::new(PathBuf::from("/repo"));
        tree.rows = vec![Row {
            path: PathBuf::from("/repo/a-very-long-file-name.rs"),
            depth: 0,
            kind: EntryKind::File,
            expanded: false,
        }];
        let max_width = tree.max_visible_width(1);
        tree.horizontal_scroll = max_width + 100;

        tree.clamp_horizontal_scroll(1);

        assert_eq!(tree.horizontal_scroll, max_width);
    }

    #[test]
    fn wheel_scroll_moves_the_viewport_without_moving_a_visible_selection() {
        let mut tree = FileTree::new(PathBuf::from("/repo"));
        tree.rows = (0..20)
            .map(|index| Row {
                path: PathBuf::from(format!("/repo/file{index}")),
                depth: 0,
                kind: EntryKind::File,
                expanded: false,
            })
            .collect();
        tree.viewport_height = 5;
        tree.cursor = 8;
        tree.scroll = 5;

        tree.scroll_view(2);
        assert_eq!(tree.scroll, 7);
        assert_eq!(tree.cursor, 8);

        tree.scroll_view(-2);
        assert_eq!(tree.scroll, 5);
        assert_eq!(tree.cursor, 8);
    }

    #[test]
    fn wheel_scroll_clamps_selection_to_the_viewport_edge() {
        let mut tree = FileTree::new(PathBuf::from("/repo"));
        tree.rows = (0..20)
            .map(|index| Row {
                path: PathBuf::from(format!("/repo/file{index}")),
                depth: 0,
                kind: EntryKind::File,
                expanded: false,
            })
            .collect();
        tree.viewport_height = 5;
        tree.cursor = 5;
        tree.scroll = 3;

        tree.scroll_view(4);
        assert_eq!(tree.scroll, 7);
        assert_eq!(tree.cursor, 7);
    }

    #[test]
    fn copy_recursively_rejects_destinations_inside_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(source.join("child")).unwrap();
        std::fs::write(source.join("file.txt"), "x").unwrap();

        let destination = source.join("nested");
        assert!(copy_recursively(&source, &destination).is_err());
        assert!(!destination.exists());
    }

    #[test]
    fn filter_searches_expanded_tree() {
        let root = PathBuf::from("/repo");
        let mut tree = FileTree::new(root.clone());
        tree.filter = "ndl".to_string();
        tree.rebuild_with(&root, &HashSet::from([PathBuf::from("/repo/src")]), |dir| {
            Ok(match dir {
                _ if dir == Path::new("/repo") => vec![
                    (PathBuf::from("/repo/src"), true),
                    (PathBuf::from("/repo/README.md"), false),
                ],
                _ if dir == Path::new("/repo/src") => {
                    vec![(PathBuf::from("/repo/src/needle.rs"), false)]
                }
                _ => Vec::new(),
            })
        });
        let paths: Vec<_> = tree.rows.iter().map(|row| row.path.as_path()).collect();
        assert!(paths.contains(&Path::new("/repo/src")));
        assert!(paths.contains(&Path::new("/repo/src/needle.rs")));
        assert!(!paths.contains(&Path::new("/repo/README.md")));
    }

    #[cfg(feature = "git")]
    #[test]
    fn git_status_includes_parent_directories() {
        fn git(dir: &Path, args: &[&str]) {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("modified.txt"), "one\n").unwrap();
        std::fs::write(root.join("sub/nested.txt"), "one\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);

        std::fs::write(root.join("modified.txt"), "two\n").unwrap();
        std::fs::write(root.join("sub/nested.txt"), "two\n").unwrap();
        std::fs::write(root.join("untracked.txt"), "new\n").unwrap();

        let statuses = load_git_status(root, &[]);

        assert_eq!(
            statuses.get(&root.join("modified.txt")),
            Some(&GitFileStatus::Modified)
        );
        assert_eq!(
            statuses.get(&root.join("sub")),
            Some(&GitFileStatus::Modified)
        );
        assert_eq!(
            statuses.get(&root.join("untracked.txt")),
            Some(&GitFileStatus::Untracked)
        );
    }

    #[test]
    fn dirty_only_view_shows_flat_file_list() {
        let root = PathBuf::from("/repo");
        let mut tree = FileTree::new(root.clone());
        tree.dirty_only = true;
        tree.git_status
            .insert(PathBuf::from("/repo/src"), GitFileStatus::Modified);
        tree.git_status
            .insert(PathBuf::from("/repo/src/main.rs"), GitFileStatus::Modified);
        tree.git_status.insert(
            PathBuf::from("/repo/untracked.txt"),
            GitFileStatus::Untracked,
        );

        tree.rebuild_with(&root, &HashSet::from([PathBuf::from("/repo/src")]), |dir| {
            Ok(match dir {
                _ if dir == Path::new("/repo") => vec![
                    (PathBuf::from("/repo/src"), true),
                    (PathBuf::from("/repo/clean.txt"), false),
                    (PathBuf::from("/repo/untracked.txt"), false),
                ],
                _ if dir == Path::new("/repo/src") => {
                    vec![(PathBuf::from("/repo/src/main.rs"), false)]
                }
                _ => Vec::new(),
            })
        });

        let rows: Vec<_> = tree
            .rows
            .iter()
            .map(|row| (row.depth, row.path.as_path()))
            .collect();
        assert_eq!(
            rows,
            vec![
                (0, Path::new("/repo/src/main.rs")),
                (0, Path::new("/repo/untracked.txt"))
            ]
        );
    }

    #[cfg(feature = "git")]
    #[test]
    fn git_status_reports_staged_dirty_files() {
        fn git(dir: &Path, args: &[&str]) {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        std::fs::write(root.join("staged.txt"), "one\n").unwrap();
        git(root, &["add", "staged.txt"]);
        git(root, &["commit", "-qm", "init"]);
        std::fs::write(root.join("staged.txt"), "two\n").unwrap();
        git(root, &["add", "staged.txt"]);
        std::fs::write(root.join("staged.txt"), "two\n").unwrap();

        let statuses = load_git_status(root, &[]);
        assert_eq!(
            statuses.get(&root.join("staged.txt")),
            Some(&GitFileStatus::Modified)
        );
    }

    #[test]
    fn dirty_rows_fall_back_to_the_accent_style() {
        let theme = &*helix_view::theme::DEFAULT_THEME;
        assert_eq!(dirty_style(theme).fg, theme.get("special").fg);
        assert!(dirty_style(theme).fg.is_some());
    }
}
