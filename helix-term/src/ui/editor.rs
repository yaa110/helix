use crate::{
    commands::{self, OnKeyCallback, OnKeyCallbackKind},
    compositor::{Component, Context, Event, EventResult},
    events::{OnModeSwitch, PostCommand},
    handlers::completion::CompletionItem,
    key,
    keymap::{KeymapResult, Keymaps},
    ui::{
        document::{render_document, LinePos, TextRenderer},
        statusline,
        text_decorations::{self, Decoration, DecorationManager, InlineDiagnostics},
        Completion, ProgressSpinners, Sidebar,
    },
};

use helix_core::{
    diagnostic::NumberOrString,
    graphemes::{next_grapheme_boundary, prev_grapheme_boundary},
    movement::Direction,
    snippets::{ActiveSnippet, Snippet},
    syntax::{self, OverlayHighlights},
    text_annotations::TextAnnotations,
    unicode::width::UnicodeWidthStr,
    visual_offset_from_block, Change, Position, Range, Selection, Transaction,
};
use helix_lsp::lsp;
use helix_view::{
    annotations::diagnostics::DiagnosticFilter,
    document::{Mode, SCRATCH_BUFFER_NAME},
    editor::{CompleteAction, CursorShapeConfig},
    graphics::{Color, CursorKind, Modifier, Rect, Style},
    input::{KeyEvent, MouseButton, MouseEvent, MouseEventKind},
    keyboard::{KeyCode, KeyModifiers},
    Document, DocumentId, Editor, Theme, View, ViewId,
};
use std::{mem::take, num::NonZeroUsize, ops, path::PathBuf, rc::Rc};

use tui::{buffer::Buffer as Surface, text::Span};

#[derive(Clone)]
struct InlineCompletionState {
    doc_id: DocumentId,
    view_id: ViewId,
    version: i32,
    cursor: usize,
    start: usize,
    end: usize,
    text: String,
    display: String,
    snippet: bool,
}

pub struct EditorView {
    pub keymaps: Keymaps,
    on_next_key: Option<(OnKeyCallback, OnKeyCallbackKind)>,
    pseudo_pending: Vec<KeyEvent>,
    pub(crate) last_insert: (commands::MappableCommand, Vec<InsertEvent>),
    pub(crate) completion: Option<Completion>,
    inline_completion: Option<InlineCompletionState>,
    inline_completion_generation: u64,
    inline_completion_last_request: Option<(DocumentId, i32, usize)>,
    spinners: ProgressSpinners,
    pub(crate) sidebar: Sidebar,
    scroll_accel: super::scroll::ScrollAccelerator,
    /// Hit regions for the buffer tabs currently rendered on screen.
    bufferline_hits: Vec<(Rect, DocumentId)>,
    /// Tracks if the terminal window is focused by reaction to terminal focus events
    terminal_focused: bool,
}

#[derive(Debug, Clone)]
pub enum InsertEvent {
    Key(KeyEvent),
    CompletionApply {
        trigger_offset: usize,
        changes: Vec<Change>,
    },
    TriggerCompletion,
    RequestCompletion,
}

impl EditorView {
    pub fn new(keymaps: Keymaps) -> Self {
        Self {
            keymaps,
            on_next_key: None,
            pseudo_pending: Vec::new(),
            last_insert: (commands::MappableCommand::normal_mode, Vec::new()),
            completion: None,
            inline_completion: None,
            inline_completion_generation: 0,
            inline_completion_last_request: None,
            spinners: ProgressSpinners::default(),
            sidebar: Sidebar::new(),
            scroll_accel: Default::default(),
            bufferline_hits: Vec::new(),
            terminal_focused: true,
        }
    }

    pub fn spinners_mut(&mut self) -> &mut ProgressSpinners {
        &mut self.spinners
    }

    pub fn sidebar_row_paths(&self) -> Vec<PathBuf> {
        self.sidebar.row_paths()
    }

    pub fn search_result_count(&self) -> usize {
        self.sidebar.search_result_count()
    }

    pub fn render_view(
        &self,
        editor: &Editor,
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        is_focused: bool,
    ) {
        let inner = view.inner_area(doc);
        let area = view.area;
        let theme = &editor.theme;
        let config = editor.config();
        let loader = editor.syn_loader.load();

        let view_offset = doc.view_offset(view.id);

        let text_annotations = view.text_annotations(doc, Some(theme));
        let mut decorations = DecorationManager::default();

        if is_focused && config.cursorline {
            decorations.add_decoration(Self::cursorline(doc, view, theme));
        }

        if is_focused && config.cursorcolumn {
            Self::highlight_cursorcolumn(doc, view, surface, theme, inner, &text_annotations);
        }

        // Set DAP highlights, if needed.
        if let Some(frame) = editor.current_stack_frame() {
            let dap_line = frame.line.saturating_sub(1);
            let style = theme.get("ui.highlight.frameline");
            let line_decoration = move |renderer: &mut TextRenderer, pos: LinePos| {
                if pos.doc_line != dap_line {
                    return;
                }
                renderer.set_style(Rect::new(inner.x, pos.visual_line, inner.width, 1), style);
            };

            decorations.add_decoration(line_decoration);
        }

        let syntax_highlighter =
            Self::doc_syntax_highlighter(doc, view_offset.anchor, inner.height, &loader);
        let mut overlays = Vec::new();

        overlays.push(Self::overlay_syntax_highlights(
            doc,
            view_offset.anchor,
            inner.height,
            &text_annotations,
        ));

        if doc
            .language_config()
            .and_then(|config| config.rainbow_brackets)
            .unwrap_or(config.rainbow_brackets)
        {
            if let Some(overlay) =
                Self::doc_rainbow_highlights(doc, view_offset.anchor, inner.height, theme, &loader)
            {
                overlays.push(overlay);
            }
        }

        if let Some(overlay) = Self::doc_document_link_highlights(doc, theme) {
            overlays.push(overlay);
        }

        Self::doc_diagnostics_highlights_into(doc, theme, &mut overlays);

        if is_focused {
            if config.lsp.auto_document_highlight {
                if let Some(overlay) = Self::doc_document_highlights(doc, view, theme) {
                    overlays.push(overlay);
                }
            }
            if let Some(tabstops) = Self::tabstop_highlights(doc, theme) {
                overlays.push(tabstops);
            }
            overlays.push(Self::doc_selection_highlights(
                editor.mode(),
                doc,
                view,
                theme,
                &config.cursor_shape,
                self.terminal_focused,
            ));
            if let Some(overlay) = Self::highlight_focused_view_elements(view, doc, theme) {
                overlays.push(overlay);
            }
        }

        let gutter_overflow = view.gutter_offset(doc) == 0;
        if !gutter_overflow {
            Self::render_gutter(
                editor,
                doc,
                view,
                view.area,
                theme,
                is_focused & self.terminal_focused,
                &mut decorations,
            );
        }

        Self::render_rulers(editor, doc, view, inner, surface, theme);

        let primary_cursor = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));
        if is_focused {
            decorations.add_decoration(text_decorations::Cursor {
                cache: &editor.cursor_cache,
                primary_cursor,
            });
        }
        let width = view.inner_width(doc);
        let config = doc.config.load();
        let enable_cursor_line = view
            .diagnostics_handler
            .show_cursorline_diagnostics(doc, view.id);
        let inline_diagnostic_config = config.inline_diagnostics.prepare(width, enable_cursor_line);
        decorations.add_decoration(InlineDiagnostics::new(
            doc,
            theme,
            primary_cursor,
            inline_diagnostic_config,
            config.end_of_line_diagnostics,
        ));
        render_document(
            surface,
            inner,
            doc,
            view_offset,
            &text_annotations,
            syntax_highlighter,
            overlays,
            theme,
            decorations,
        );

        if is_focused
            && self.inline_completion.as_ref().is_some_and(|state| {
                state.doc_id == doc.id()
                    && state.view_id == view.id
                    && state.version == doc.version()
            })
        {
            if let Some(state) = self.inline_completion.as_ref() {
                let text = doc.text().slice(..);
                if let Some(pos) = view.screen_coords_at_pos(doc, text, state.cursor) {
                    let x = inner.x + pos.col as u16;
                    let y = inner.y + pos.row as u16;
                    let width = inner.right().saturating_sub(x) as usize;
                    let style = theme
                        .try_get("ui.virtual.inline")
                        .or_else(|| theme.try_get("ui.text.inactive"))
                        .or_else(|| theme.try_get("ui.linenr"))
                        .unwrap_or_default();
                    surface.set_stringn(x, y, &state.display, width, style);
                }
            }
        }

        // if we're not at the edge of the screen, draw a right border
        if viewport.right() != view.area.right() {
            let x = area.right();
            let border_style = theme.get("ui.window");
            for y in area.top()..area.bottom() {
                surface[(x, y)]
                    .set_symbol(tui::symbols::line::VERTICAL)
                    //.set_symbol(" ")
                    .set_style(border_style);
            }
        }

        if config.inline_diagnostics.disabled()
            && config.end_of_line_diagnostics == DiagnosticFilter::Disable
        {
            Self::render_diagnostics(doc, view, inner, surface, theme);
        }
    }

    pub fn render_rulers(
        editor: &Editor,
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        theme: &Theme,
    ) {
        let editor_rulers = &editor.config().rulers;
        let ruler_theme = theme
            .try_get("ui.virtual.ruler")
            .unwrap_or_else(|| Style::default().bg(Color::Red));

        let rulers = doc
            .language_config()
            .and_then(|config| config.rulers.as_ref())
            .unwrap_or(editor_rulers);

        let view_offset = doc.view_offset(view.id);

        rulers
            .iter()
            // View might be horizontally scrolled, convert from absolute distance
            // from the 1st column to relative distance from left of viewport
            .filter_map(|ruler| ruler.checked_sub(1 + view_offset.horizontal_offset as u16))
            .filter(|ruler| ruler < &viewport.width)
            .map(|ruler| viewport.clip_left(ruler).with_width(1))
            .for_each(|area| surface.set_style(area, ruler_theme))
    }

    fn viewport_byte_range(
        text: helix_core::RopeSlice,
        row: usize,
        height: u16,
    ) -> std::ops::Range<usize> {
        // Calculate viewport byte ranges:
        // Saturating subs to make it inclusive zero indexing.
        let last_line = text.len_lines().saturating_sub(1);
        let last_visible_line = (row + height as usize).saturating_sub(1).min(last_line);
        let start = text.line_to_byte(row.min(last_line));
        let end = text.line_to_byte(last_visible_line + 1);

        start..end
    }

    /// Get the syntax highlighter for a document in a view represented by the first line
    /// and column (`offset`) and the last line. This is done instead of using a view
    /// directly to enable rendering syntax highlighted docs anywhere (eg. picker preview)
    pub fn doc_syntax_highlighter<'editor>(
        doc: &'editor Document,
        anchor: usize,
        height: u16,
        loader: &'editor syntax::Loader,
    ) -> Option<syntax::Highlighter<'editor>> {
        let syntax = doc.syntax()?;
        let text = doc.text().slice(..);
        let row = text.char_to_line(anchor.min(text.len_chars()));
        let range = Self::viewport_byte_range(text, row, height);
        let range = range.start as u32..range.end as u32;

        let highlighter = syntax.highlighter(text, loader, range);
        Some(highlighter)
    }

    pub fn overlay_syntax_highlights(
        doc: &Document,
        anchor: usize,
        height: u16,
        text_annotations: &TextAnnotations,
    ) -> OverlayHighlights {
        let text = doc.text().slice(..);
        let row = text.char_to_line(anchor.min(text.len_chars()));

        let mut range = Self::viewport_byte_range(text, row, height);
        range = text.byte_to_char(range.start)..text.byte_to_char(range.end);

        text_annotations.collect_overlay_highlights(range)
    }

    pub fn doc_rainbow_highlights(
        doc: &Document,
        anchor: usize,
        height: u16,
        theme: &Theme,
        loader: &syntax::Loader,
    ) -> Option<OverlayHighlights> {
        let syntax = doc.syntax()?;
        let text = doc.text().slice(..);
        let row = text.char_to_line(anchor.min(text.len_chars()));
        let visible_range = Self::viewport_byte_range(text, row, height);
        let start = syntax::child_for_byte_range(
            &syntax.tree().root_node(),
            visible_range.start as u32..visible_range.end as u32,
        )
        .map_or(visible_range.start as u32, |node| node.start_byte());
        let range = start..visible_range.end as u32;

        Some(syntax.rainbow_highlights(text, theme.rainbow_length(), loader, range))
    }

    /// Get highlight spans for document diagnostics
    pub fn doc_diagnostics_highlights_into(
        doc: &Document,
        theme: &Theme,
        overlay_highlights: &mut Vec<OverlayHighlights>,
    ) {
        // Skip redundant work if no diagnostics.
        if doc.diagnostics().is_empty() {
            return;
        }

        use helix_core::diagnostic::{DiagnosticTag, Range, Severity};
        let get_scope_of = |scope| {
            theme
                .find_highlight_exact(scope)
                // get one of the themes below as fallback values
                .or_else(|| theme.find_highlight_exact("diagnostic"))
                .or_else(|| theme.find_highlight_exact("ui.cursor"))
                .or_else(|| theme.find_highlight_exact("ui.selection"))
                .expect(
                    "at least one of the following scopes must be defined in the theme: `diagnostic`, `ui.cursor`, or `ui.selection`",
                )
        };

        // Diagnostic tags
        let unnecessary = theme.find_highlight_exact("diagnostic.unnecessary");
        let deprecated = theme.find_highlight_exact("diagnostic.deprecated");

        let mut default_vec = Vec::new();
        let mut info_vec = Vec::new();
        let mut hint_vec = Vec::new();
        let mut warning_vec = Vec::new();
        let mut error_vec = Vec::new();
        let mut unnecessary_vec = Vec::new();
        let mut deprecated_vec = Vec::new();

        let push_diagnostic = |vec: &mut Vec<ops::Range<usize>>, range: Range| {
            // If any diagnostic overlaps ranges with the prior diagnostic,
            // merge the two together. Otherwise push a new span.
            match vec.last_mut() {
                Some(existing_range) if range.start <= existing_range.end => {
                    // This branch merges overlapping diagnostics, assuming that the current
                    // diagnostic starts on range.start or later. If this assertion fails,
                    // we will discard some part of `diagnostic`. This implies that
                    // `doc.diagnostics()` is not sorted by `diagnostic.range`.
                    debug_assert!(existing_range.start <= range.start);
                    existing_range.end = range.end.max(existing_range.end)
                }
                _ => vec.push(range.start..range.end),
            }
        };

        for diagnostic in doc.diagnostics() {
            // Separate diagnostics into different Vecs by severity.
            let vec = match diagnostic.severity {
                Some(Severity::Info) => &mut info_vec,
                Some(Severity::Hint) => &mut hint_vec,
                Some(Severity::Warning) => &mut warning_vec,
                Some(Severity::Error) => &mut error_vec,
                _ => &mut default_vec,
            };

            // If the diagnostic has tags and a non-warning/error severity, skip rendering
            // the diagnostic as info/hint/default and only render it as unnecessary/deprecated
            // instead. For warning/error diagnostics, render both the severity highlight and
            // the tag highlight.
            if diagnostic.tags.is_empty()
                || matches!(
                    diagnostic.severity,
                    Some(Severity::Warning | Severity::Error)
                )
            {
                push_diagnostic(vec, diagnostic.range);
            }

            for tag in &diagnostic.tags {
                match tag {
                    DiagnosticTag::Unnecessary => {
                        if unnecessary.is_some() {
                            push_diagnostic(&mut unnecessary_vec, diagnostic.range)
                        }
                    }
                    DiagnosticTag::Deprecated => {
                        if deprecated.is_some() {
                            push_diagnostic(&mut deprecated_vec, diagnostic.range)
                        }
                    }
                }
            }
        }

        overlay_highlights.push(OverlayHighlights::Homogeneous {
            highlight: get_scope_of("diagnostic"),
            ranges: default_vec,
        });
        if let Some(highlight) = unnecessary {
            overlay_highlights.push(OverlayHighlights::Homogeneous {
                highlight,
                ranges: unnecessary_vec,
            });
        }
        if let Some(highlight) = deprecated {
            overlay_highlights.push(OverlayHighlights::Homogeneous {
                highlight,
                ranges: deprecated_vec,
            });
        }
        overlay_highlights.extend([
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.info"),
                ranges: info_vec,
            },
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.hint"),
                ranges: hint_vec,
            },
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.warning"),
                ranges: warning_vec,
            },
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.error"),
                ranges: error_vec,
            },
        ]);
    }

    pub fn doc_document_highlights(
        doc: &Document,
        view: &View,
        theme: &Theme,
    ) -> Option<OverlayHighlights> {
        let ranges = doc.document_highlights(view.id)?;
        if ranges.is_empty() {
            return None;
        }

        let highlight = theme
            .find_highlight_exact("ui.highlight")
            .or_else(|| theme.find_highlight_exact("ui.selection"))
            .or_else(|| theme.find_highlight_exact("ui.cursor"))?;

        Some(OverlayHighlights::Homogeneous {
            highlight,
            ranges: ranges.to_vec(),
        })
    }

    pub fn doc_document_link_highlights(
        doc: &Document,
        theme: &Theme,
    ) -> Option<OverlayHighlights> {
        let highlight = theme
            .find_highlight_exact("markup.link.url")
            .or_else(|| theme.find_highlight_exact("markup.link"))?;

        if doc.document_links.is_empty() {
            return None;
        }

        let mut ranges: Vec<ops::Range<usize>> = Vec::new();
        for link in &doc.document_links {
            if link.start >= link.end {
                continue;
            }

            match ranges.last_mut() {
                Some(existing_range) if link.start <= existing_range.end => {
                    existing_range.end = existing_range.end.max(link.end);
                }
                _ => ranges.push(link.start..link.end),
            }
        }

        if ranges.is_empty() {
            return None;
        }

        Some(OverlayHighlights::Homogeneous { highlight, ranges })
    }

    /// Get highlight spans for selections in a document view.
    pub fn doc_selection_highlights(
        mode: Mode,
        doc: &Document,
        view: &View,
        theme: &Theme,
        cursor_shape_config: &CursorShapeConfig,
        is_terminal_focused: bool,
    ) -> OverlayHighlights {
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id);
        let primary_idx = selection.primary_index();

        let cursorkind = cursor_shape_config.from_mode(mode);
        let cursor_is_block = cursorkind == CursorKind::Block;

        let selection_scope = theme
            .find_highlight_exact("ui.selection")
            .expect("could not find `ui.selection` scope in the theme!");
        let primary_selection_scope = theme
            .find_highlight_exact("ui.selection.primary")
            .unwrap_or(selection_scope);

        let base_cursor_scope = theme
            .find_highlight_exact("ui.cursor")
            .unwrap_or(selection_scope);
        let base_primary_cursor_scope = theme
            .find_highlight("ui.cursor.primary")
            .unwrap_or(base_cursor_scope);

        let cursor_scope = match mode {
            Mode::Insert => theme.find_highlight_exact("ui.cursor.insert"),
            Mode::Select => theme.find_highlight_exact("ui.cursor.select"),
            Mode::Normal => theme.find_highlight_exact("ui.cursor.normal"),
        }
        .unwrap_or(base_cursor_scope);

        let primary_cursor_scope = match mode {
            Mode::Insert => theme.find_highlight_exact("ui.cursor.primary.insert"),
            Mode::Select => theme.find_highlight_exact("ui.cursor.primary.select"),
            Mode::Normal => theme.find_highlight_exact("ui.cursor.primary.normal"),
        }
        .unwrap_or(base_primary_cursor_scope);

        let mut spans = Vec::new();
        for (i, range) in selection.iter().enumerate() {
            let selection_is_primary = i == primary_idx;
            let (cursor_scope, selection_scope) = if selection_is_primary {
                (primary_cursor_scope, primary_selection_scope)
            } else {
                (cursor_scope, selection_scope)
            };

            // Special-case: cursor at end of the rope.
            if range.head == range.anchor && range.head == text.len_chars() {
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    // Bar and underline cursors are drawn by the terminal
                    // BUG: If the editor area loses focus while having a bar or
                    // underline cursor (eg. when a regex prompt has focus) then
                    // the primary cursor will be invisible. This doesn't happen
                    // with block cursors since we manually draw *all* cursors.
                    spans.push((cursor_scope, range.head..range.head + 1));
                }
                continue;
            }

            let range = range.min_width_1(text);
            if range.head > range.anchor {
                // Standard case.
                let cursor_start = prev_grapheme_boundary(text, range.head);
                // non block cursors look like they exclude the cursor
                let selection_end =
                    if selection_is_primary && !cursor_is_block && mode != Mode::Insert {
                        range.head
                    } else {
                        cursor_start
                    };
                spans.push((selection_scope, range.anchor..selection_end));
                // add block cursors
                // skip primary cursor if terminal is unfocused - terminal cursor is used in that case
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    spans.push((cursor_scope, cursor_start..range.head));
                }
            } else {
                // Reverse case.
                let cursor_end = next_grapheme_boundary(text, range.head);
                // add block cursors
                // skip primary cursor if terminal is unfocused - terminal cursor is used in that case
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    spans.push((cursor_scope, range.head..cursor_end));
                }
                // non block cursors look like they exclude the cursor
                let selection_start = if selection_is_primary
                    && !cursor_is_block
                    && !(mode == Mode::Insert && cursor_end == range.anchor)
                {
                    range.head
                } else {
                    cursor_end
                };
                spans.push((selection_scope, selection_start..range.anchor));
            }
        }

        OverlayHighlights::Heterogenous { highlights: spans }
    }

    /// Render brace match, etc (meant for the focused view only)
    pub fn highlight_focused_view_elements(
        view: &View,
        doc: &Document,
        theme: &Theme,
    ) -> Option<OverlayHighlights> {
        // Highlight matching braces
        let syntax = doc.syntax()?;
        let highlight = theme.find_highlight_exact("ui.cursor.match")?;
        let text = doc.text().slice(..);
        let pos = doc.selection(view.id).primary().cursor(text);
        let pos = helix_core::match_brackets::find_matching_bracket(syntax, text, pos)?;
        Some(OverlayHighlights::single(highlight, pos..pos + 1))
    }

    pub fn tabstop_highlights(doc: &Document, theme: &Theme) -> Option<OverlayHighlights> {
        let snippet = doc.active_snippet.as_ref()?;
        let highlight = theme.find_highlight_exact("tabstop")?;
        let mut ranges = Vec::new();
        for tabstop in snippet.tabstops() {
            ranges.extend(tabstop.ranges.iter().map(|range| range.start..range.end));
        }
        Some(OverlayHighlights::Homogeneous { highlight, ranges })
    }

    /// Render a VSCode-like bufferline at the top and return clickable tab regions.
    pub fn render_bufferline(
        editor: &Editor,
        viewport: Rect,
        surface: &mut Surface,
    ) -> Vec<(Rect, DocumentId)> {
        let scratch = PathBuf::from(SCRATCH_BUFFER_NAME);
        let theme = &editor.theme;
        surface.clear_with(
            viewport,
            theme
                .try_get("ui.bufferline.background")
                .unwrap_or_else(|| theme.get("ui.statusline")),
        );

        let accent = theme.get("special").fg.unwrap_or(Color::Reset);
        let active = theme
            .try_get("ui.bufferline.active")
            .unwrap_or_else(|| theme.get("ui.statusline.active"))
            .fg(accent)
            .remove_modifier(Modifier::BOLD);
        let inactive = theme
            .try_get("ui.bufferline")
            .unwrap_or_else(|| theme.get("ui.statusline.inactive"));
        let modified_style = theme
            .try_get("ui.bufferline.modified")
            .unwrap_or_else(|| theme.get("diff.delta"));
        let separator_style = theme
            .try_get("ui.bufferline.separator")
            .unwrap_or_else(|| theme.get("ui.linenr"));

        let current_doc = view!(editor).doc;
        let docs: Vec<&Document> = editor
            .documents()
            .filter(|doc| !doc.is_pristine_scratch())
            .collect();
        let current_index = docs
            .iter()
            .position(|doc| doc.id() == current_doc)
            .unwrap_or(0);

        // Keep the active tab visible by scrolling the tab strip when needed.
        let label_for = |doc: &Document| {
            let path = doc.path().unwrap_or(&scratch);
            let fname = path
                .file_name()
                .unwrap_or_default()
                .to_str()
                .unwrap_or_default();
            let icon = crate::ui::icons::file_icon(path);
            (icon, fname.to_string(), format!(" {icon} {fname} "))
        };
        let widths: Vec<usize> = docs
            .iter()
            .map(|doc| label_for(doc).2.width() + usize::from(doc.is_modified()) * 3)
            .collect();
        let mut start = 0;
        while start < current_index {
            let width: usize = widths[start..=current_index].iter().sum();
            let separators = current_index.saturating_sub(start);
            if width + separators <= viewport.width as usize {
                break;
            }
            start += 1;
        }

        let right = viewport.right();
        let mut x = viewport.x;
        let mut hits = Vec::new();
        for (index, doc) in docs.iter().enumerate().skip(start) {
            if x >= right {
                break;
            }

            if index > start {
                x = surface
                    .set_stringn(
                        x,
                        viewport.y,
                        "│",
                        right.saturating_sub(x) as usize,
                        separator_style,
                    )
                    .0;
                if x >= right {
                    break;
                }
            }

            let tab_start = x;
            let (icon, fname, label) = label_for(doc);
            let style = if current_doc == doc.id() {
                active
            } else {
                inactive
            };
            let path = doc.path().unwrap_or(&scratch);
            let icon_style = style.patch(crate::ui::icons::file_icon_style(path));
            let icon_width = icon.width();
            x = surface
                .set_stringn(x, viewport.y, " ", right.saturating_sub(x) as usize, style)
                .0;
            x = surface
                .set_stringn(
                    x,
                    viewport.y,
                    icon,
                    right.saturating_sub(x) as usize,
                    icon_style,
                )
                .0;
            let rest = format!(" {fname} ");
            x = surface
                .set_stringn(
                    x,
                    viewport.y,
                    &rest,
                    right.saturating_sub(x) as usize,
                    style,
                )
                .0;
            let _ = (label, icon_width);
            if doc.is_modified() && x < right {
                x = surface
                    .set_stringn(
                        x,
                        viewport.y,
                        " ● ",
                        right.saturating_sub(x) as usize,
                        modified_style,
                    )
                    .0;
            }
            let tab_end = x.min(right);
            if tab_end > tab_start {
                hits.push((
                    Rect::new(tab_start, viewport.y, tab_end - tab_start, 1),
                    doc.id(),
                ));
            }
        }
        hits
    }

    /// Render the breadcrumb bar below the buffer tabs.
    pub fn render_breadcrumbs(editor: &Editor, viewport: Rect, surface: &mut Surface) {
        let theme = &editor.theme;
        let background = theme
            .try_get("ui.bufferline.background")
            .unwrap_or_else(|| theme.get("ui.background"));
        surface.clear_with(viewport, background);

        let doc_id = view!(editor).doc;
        let Some(doc) = editor.document(doc_id) else {
            return;
        };
        // An untouched scratch buffer is just an empty editor placeholder, not
        // a real open file. Keep the breadcrumb row blank for it.
        if doc.is_pristine_scratch() {
            return;
        }
        let Some(path) = doc.path() else {
            surface.set_stringn(
                viewport.x.saturating_add(1),
                viewport.y,
                SCRATCH_BUFFER_NAME,
                viewport.width.saturating_sub(1) as usize,
                theme.get("ui.text.inactive"),
            );
            return;
        };

        let mut parts: Vec<String> = Vec::new();
        if let Ok(relative) = path.strip_prefix(&editor.workspace_root) {
            if let Some(root) = editor.workspace_root.file_name() {
                parts.push(root.to_string_lossy().into_owned());
            }
            for component in relative.components() {
                if let std::path::Component::Normal(part) = component {
                    parts.push(part.to_string_lossy().into_owned());
                }
            }
        } else {
            for component in path.components() {
                if let std::path::Component::Normal(part) = component {
                    parts.push(part.to_string_lossy().into_owned());
                }
            }
        }
        if parts.is_empty() {
            parts.push(SCRATCH_BUFFER_NAME.to_string());
        }

        let inactive = theme
            .try_get_exact("ui.breadcrumbs")
            .unwrap_or_else(|| theme.get("ui.text.inactive"));
        let active = theme
            .try_get_exact("ui.breadcrumbs.current")
            .unwrap_or_else(|| theme.get("ui.text"));
        let separator = theme.get("ui.linenr");
        let right = viewport.right();
        let mut x = viewport.x.saturating_add(1);
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                x = surface
                    .set_stringn(
                        x,
                        viewport.y,
                        " ❯ ",
                        right.saturating_sub(x) as usize,
                        separator,
                    )
                    .0;
            }
            let style = if index + 1 == parts.len() {
                active
            } else {
                inactive
            };
            x = surface
                .set_stringn(x, viewport.y, part, right.saturating_sub(x) as usize, style)
                .0;
            if x >= right {
                break;
            }
        }
    }

    pub fn render_gutter<'d>(
        editor: &'d Editor,
        doc: &'d Document,
        view: &View,
        viewport: Rect,
        theme: &Theme,
        is_focused: bool,
        decoration_manager: &mut DecorationManager<'d>,
    ) {
        let text = doc.text().slice(..);
        let cursors: Rc<[_]> = doc
            .selection(view.id)
            .iter()
            .map(|range| range.cursor_line(text))
            .collect();

        let mut offset = 0;

        let gutter_style = theme.get("ui.gutter");
        let gutter_selected_style = theme.get("ui.gutter.selected");
        let gutter_style_virtual = theme.get("ui.gutter.virtual");
        let gutter_selected_style_virtual = theme.get("ui.gutter.selected.virtual");

        for gutter_type in view.gutters() {
            let mut gutter = gutter_type.style(editor, doc, view, theme, is_focused);
            let width = gutter_type.width(view, doc);
            // avoid lots of small allocations by reusing a text buffer for each line
            let mut text = String::with_capacity(width);
            let cursors = cursors.clone();
            let gutter_decoration = move |renderer: &mut TextRenderer, pos: LinePos| {
                // TODO handle softwrap in gutters
                let selected = cursors.contains(&pos.doc_line);
                let x = viewport.x + offset;
                let y = pos.visual_line;

                let gutter_style = match (selected, pos.first_visual_line) {
                    (false, true) => gutter_style,
                    (true, true) => gutter_selected_style,
                    (false, false) => gutter_style_virtual,
                    (true, false) => gutter_selected_style_virtual,
                };

                if let Some(style) =
                    gutter(pos.doc_line, selected, pos.first_visual_line, &mut text)
                {
                    renderer.set_stringn(x, y, &text, width, gutter_style.patch(style));
                } else {
                    renderer.set_style(
                        Rect {
                            x,
                            y,
                            width: width as u16,
                            height: 1,
                        },
                        gutter_style,
                    );
                }
                text.clear();
            };
            decoration_manager.add_decoration(gutter_decoration);

            offset += width as u16;
        }
    }

    pub fn render_diagnostics(
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        theme: &Theme,
    ) {
        use helix_core::diagnostic::Severity;
        use tui::{
            layout::Alignment,
            text::Text,
            widgets::{Paragraph, Widget, Wrap},
        };

        let cursor = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));

        let diagnostics = doc.diagnostics().iter().filter(|diagnostic| {
            diagnostic.range.start <= cursor && diagnostic.range.end >= cursor
        });

        let warning = theme.get("warning");
        let error = theme.get("error");
        let info = theme.get("info");
        let hint = theme.get("hint");

        let mut lines = Vec::new();
        let background_style = theme.get("ui.background");
        for diagnostic in diagnostics {
            let style = Style::reset()
                .patch(background_style)
                .patch(match diagnostic.severity {
                    Some(Severity::Error) => error,
                    Some(Severity::Warning) | None => warning,
                    Some(Severity::Info) => info,
                    Some(Severity::Hint) => hint,
                });
            let text = Text::styled(&diagnostic.message, style);
            lines.extend(text.lines);
            let code = diagnostic.code.as_ref().map(|x| match x {
                NumberOrString::Number(n) => format!("({n})"),
                NumberOrString::String(s) => format!("({s})"),
            });
            if let Some(code) = code {
                let span = Span::styled(code, style);
                lines.push(span.into());
            }
        }

        let text = Text::from(lines);
        let paragraph = Paragraph::new(&text)
            .alignment(Alignment::Right)
            .wrap(Wrap { trim: true });
        let width = 100.min(viewport.width);
        let height = 15.min(viewport.height);
        paragraph.render(
            Rect::new(viewport.right() - width, viewport.y + 1, width, height),
            surface,
        );
    }

    /// Apply the highlighting on the lines where a cursor is active
    pub fn cursorline(doc: &Document, view: &View, theme: &Theme) -> impl Decoration {
        let text = doc.text().slice(..);
        // TODO only highlight the visual line that contains the cursor instead of the full visual line
        let primary_line = doc.selection(view.id).primary().cursor_line(text);

        // The secondary_lines do contain the primary_line, it doesn't matter
        // as the else-if clause in the loop later won't test for the
        // secondary_lines if primary_line == line.
        // It's used inside a loop so the collect isn't needless:
        // https://github.com/rust-lang/rust-clippy/issues/6164
        #[allow(clippy::needless_collect)]
        let secondary_lines: Vec<_> = doc
            .selection(view.id)
            .iter()
            .map(|range| range.cursor_line(text))
            .collect();

        let primary_style = theme.get("ui.cursorline.primary");
        let secondary_style = theme.get("ui.cursorline.secondary");
        let viewport = view.area;

        move |renderer: &mut TextRenderer, pos: LinePos| {
            let area = Rect::new(viewport.x, pos.visual_line, viewport.width, 1);
            if primary_line == pos.doc_line {
                renderer.set_style(area, primary_style);
            } else if secondary_lines.binary_search(&pos.doc_line).is_ok() {
                renderer.set_style(area, secondary_style);
            }
        }
    }

    /// Apply the highlighting on the columns where a cursor is active
    pub fn highlight_cursorcolumn(
        doc: &Document,
        view: &View,
        surface: &mut Surface,
        theme: &Theme,
        viewport: Rect,
        text_annotations: &TextAnnotations,
    ) {
        let text = doc.text().slice(..);

        // Manual fallback behaviour:
        // ui.cursorcolumn.{p/s} -> ui.cursorcolumn -> ui.cursorline.{p/s}
        let primary_style = theme
            .try_get_exact("ui.cursorcolumn.primary")
            .or_else(|| theme.try_get_exact("ui.cursorcolumn"))
            .unwrap_or_else(|| theme.get("ui.cursorline.primary"));
        let secondary_style = theme
            .try_get_exact("ui.cursorcolumn.secondary")
            .or_else(|| theme.try_get_exact("ui.cursorcolumn"))
            .unwrap_or_else(|| theme.get("ui.cursorline.secondary"));

        let inner_area = view.inner_area(doc);

        let selection = doc.selection(view.id);
        let view_offset = doc.view_offset(view.id);
        let primary = selection.primary();
        let text_format = doc.text_format(viewport.width, None);
        for range in selection.iter() {
            let is_primary = primary == *range;
            let cursor = range.cursor(text);

            let Position { col, .. } =
                visual_offset_from_block(text, cursor, cursor, &text_format, text_annotations).0;

            // if the cursor is horizontally in the view
            if col >= view_offset.horizontal_offset
                && inner_area.width > (col - view_offset.horizontal_offset) as u16
            {
                let area = Rect::new(
                    inner_area.x + (col - view_offset.horizontal_offset) as u16,
                    view.area.y,
                    1,
                    view.area.height,
                );
                if is_primary {
                    surface.set_style(area, primary_style)
                } else {
                    surface.set_style(area, secondary_style)
                }
            }
        }
    }

    /// Handle events by looking them up in `self.keymaps`. Returns None
    /// if event was handled (a command was executed or a subkeymap was
    /// activated). Only KeymapResult::{NotFound, Cancelled} is returned
    /// otherwise.
    fn handle_keymap_event(
        &mut self,
        mode: Mode,
        cxt: &mut commands::Context,
        event: KeyEvent,
    ) -> Option<KeymapResult> {
        let mut last_mode = mode;
        self.pseudo_pending.extend(self.keymaps.pending());
        let key_result = self.keymaps.get(mode, event);
        cxt.editor.autoinfo = self.keymaps.sticky().map(|node| node.infobox());

        let mut execute_command = |command: &commands::MappableCommand| {
            command.execute(cxt);
            helix_event::dispatch(PostCommand { command, cx: cxt });

            let current_mode = cxt.editor.mode();
            if current_mode != last_mode {
                helix_event::dispatch(OnModeSwitch {
                    old_mode: last_mode,
                    new_mode: current_mode,
                    cx: cxt,
                });

                // HAXX: if we just entered insert mode from normal, clear key buf
                // and record the command that got us into this mode.
                if current_mode == Mode::Insert {
                    // how we entered insert mode is important, and we should track that so
                    // we can repeat the side effect.
                    self.last_insert.0 = command.clone();
                    self.last_insert.1.clear();
                }
            }

            last_mode = current_mode;
        };

        match &key_result {
            KeymapResult::Matched(command) => {
                execute_command(command);
            }
            KeymapResult::Pending(node) => cxt.editor.autoinfo = Some(node.infobox()),
            KeymapResult::MatchedSequence(commands) => {
                for command in commands {
                    execute_command(command);
                }
            }
            KeymapResult::NotFound | KeymapResult::Cancelled(_) => return Some(key_result),
        }
        None
    }

    fn insert_mode(&mut self, cx: &mut commands::Context, event: KeyEvent) {
        if self.inline_completion.is_some() {
            if event == key!(Tab) && self.accept_inline_completion(cx) {
                return;
            }
            self.clear_inline_completion();
        }
        if let Some(keyresult) = self.handle_keymap_event(Mode::Insert, cx, event) {
            match keyresult {
                KeymapResult::NotFound => {
                    if !self.on_next_key(OnKeyCallbackKind::Fallback, cx, event) {
                        if let Some(ch) = event.char() {
                            commands::insert::insert_char(cx, ch)
                        }
                    }
                }
                KeymapResult::Cancelled(pending) => {
                    for ev in pending {
                        match ev.char() {
                            Some(ch) => commands::insert::insert_char(cx, ch),
                            None => {
                                if let KeymapResult::Matched(command) =
                                    self.keymaps.get(Mode::Insert, ev)
                                {
                                    command.execute(cx);
                                }
                            }
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    fn command_mode(&mut self, mode: Mode, cxt: &mut commands::Context, event: KeyEvent) {
        match (event, cxt.editor.count) {
            // If the count is already started and the input is a number, always continue the count.
            (key!(i @ '0'..='9'), Some(count)) => {
                let i = i.to_digit(10).unwrap() as usize;
                let count = count.get() * 10 + i;
                if count > 100_000_000 {
                    return;
                }
                cxt.editor.count = NonZeroUsize::new(count);
            }
            // A non-zero digit will start the count if that number isn't used by a keymap.
            (key!(i @ '1'..='9'), None) if !self.keymaps.contains_key(mode, event) => {
                let i = i.to_digit(10).unwrap() as usize;
                cxt.editor.count = NonZeroUsize::new(i);
            }
            // special handling for repeat operator
            (key!('.'), _) if self.keymaps.pending().is_empty() => {
                for _ in 0..cxt.editor.count.map_or(1, NonZeroUsize::into) {
                    // first execute whatever put us into insert mode
                    self.last_insert.0.execute(cxt);
                    let mut last_savepoint = None;
                    let mut last_request_savepoint = None;
                    // then replay the inputs
                    for key in self.last_insert.1.clone() {
                        match key {
                            InsertEvent::Key(key) => self.insert_mode(cxt, key),
                            InsertEvent::CompletionApply {
                                trigger_offset,
                                changes,
                            } => {
                                let (view, doc) = current!(cxt.editor);

                                if let Some(last_savepoint) = last_savepoint.as_deref() {
                                    doc.restore(view, last_savepoint, true);
                                }

                                let text = doc.text().slice(..);
                                let cursor = doc.selection(view.id).primary().cursor(text);

                                let shift_position = |pos: usize| -> usize {
                                    (pos + cursor).saturating_sub(trigger_offset)
                                };

                                let tx = Transaction::change(
                                    doc.text(),
                                    changes.iter().cloned().map(|(start, end, t)| {
                                        (shift_position(start), shift_position(end), t)
                                    }),
                                );
                                doc.apply(&tx, view.id);
                            }
                            InsertEvent::TriggerCompletion => {
                                last_savepoint = take(&mut last_request_savepoint);
                            }
                            InsertEvent::RequestCompletion => {
                                let (view, doc) = current!(cxt.editor);
                                last_request_savepoint = Some(doc.savepoint(view));
                            }
                        }
                    }
                }
                cxt.editor.count = None;
            }
            _ => {
                // set the count
                cxt.count = cxt.editor.count;
                // TODO: edge case: 0j -> reset to 1
                // if this fails, count was Some(0)
                // debug_assert!(cxt.count != 0);

                // set the register
                cxt.register = cxt.editor.selected_register.take();

                let res = self.handle_keymap_event(mode, cxt, event);
                if matches!(&res, Some(KeymapResult::NotFound)) {
                    self.on_next_key(OnKeyCallbackKind::Fallback, cxt, event);
                }
                if self.keymaps.pending().is_empty() {
                    cxt.editor.count = None
                } else {
                    cxt.editor.selected_register = cxt.register.take();
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_completion(
        &mut self,
        editor: &mut Editor,
        items: Vec<CompletionItem>,
        trigger_offset: usize,
        size: Rect,
    ) -> Option<Rect> {
        let mut completion = Completion::new(editor, items, trigger_offset);

        if completion.is_empty() {
            // skip if we got no completion results
            return None;
        }

        let area = completion.area(size, editor);
        editor.last_completion = Some(CompleteAction::Triggered);
        self.last_insert.1.push(InsertEvent::TriggerCompletion);

        // TODO : propagate required size on resize to completion too
        self.completion = Some(completion);
        Some(area)
    }

    pub fn clear_completion(&mut self, editor: &mut Editor) -> Option<OnKeyCallback> {
        self.completion = None;
        let mut on_next_key: Option<OnKeyCallback> = None;
        editor.handlers.completions.request_controller.restart();
        editor.handlers.completions.active_completions.clear();
        if let Some(last_completion) = editor.last_completion.take() {
            match last_completion {
                CompleteAction::Triggered => (),
                CompleteAction::Applied {
                    trigger_offset,
                    changes,
                    placeholder,
                } => {
                    self.last_insert.1.push(InsertEvent::CompletionApply {
                        trigger_offset,
                        changes,
                    });
                    on_next_key = placeholder.then_some(Box::new(|cx, key| {
                        if let Some(c) = key.char() {
                            let (view, doc) = current!(cx.editor);
                            if let Some(snippet) = &doc.active_snippet {
                                doc.apply(&snippet.delete_placeholder(doc.text()), view.id);
                            }
                            commands::insert::insert_char(cx, c);
                        }
                    }))
                }
                CompleteAction::Selected { savepoint } => {
                    let (view, doc) = current!(editor);
                    doc.restore(view, &savepoint, false);
                }
            }
        }
        on_next_key
    }

    fn clear_inline_completion(&mut self) {
        self.inline_completion = None;
    }

    fn accept_inline_completion(&mut self, cx: &mut commands::Context) -> bool {
        let Some(state) = self.inline_completion.take() else {
            return false;
        };
        let (view, doc) = helix_view::current!(cx.editor);
        if state.doc_id != doc.id()
            || state.view_id != view.id
            || state.version != doc.version()
            || state.start > state.end
            || state.end > doc.text().len_chars()
        {
            return false;
        }

        if state.snippet {
            let Ok(snippet) = Snippet::parse(&state.text) else {
                return false;
            };
            let start = state.start;
            let end = state.end;
            let selection = Selection::single(start, end);
            let (transaction, selection, rendered) = snippet.render(
                doc.text(),
                &selection,
                |_| (start, end),
                &mut doc.snippet_ctx(),
            );
            doc.apply(&transaction, view.id);
            doc.set_selection(view.id, selection);
            doc.active_snippet = ActiveSnippet::new(rendered);
        } else {
            let start = state.start;
            let end = state.end;
            let inserted = state.text.chars().count();
            let transaction = Transaction::change(
                doc.text(),
                std::iter::once((start, end, Some(state.text.into()))),
            );
            doc.apply(&transaction, view.id);
            doc.set_selection(view.id, Selection::point(start + inserted));
        }
        doc.append_changes_to_history(view);
        let view_id = view.id;
        cx.editor.ensure_cursor_in_view(view_id);
        cx.editor.needs_redraw = true;
        true
    }

    fn font_preview(text: &str) -> String {
        text.lines().next().unwrap_or_default().to_string()
    }

    fn snippet_preview(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                continue;
            }
            if ch != '$' {
                out.push(ch);
                continue;
            }
            match chars.peek().copied() {
                Some('{') => {
                    chars.next();
                    let mut body = String::new();
                    for inner in chars.by_ref() {
                        if inner == '}' {
                            break;
                        }
                        body.push(inner);
                    }
                    if let Some((_, default)) = body.split_once(':') {
                        out.push_str(default);
                    }
                }
                Some(next) if next.is_ascii_digit() => {
                    while matches!(chars.peek(), Some(next) if next.is_ascii_digit()) {
                        chars.next();
                    }
                }
                Some(next) if next.is_alphabetic() || next == '_' => {
                    while matches!(chars.peek(), Some(next) if next.is_alphanumeric() || *next == '_')
                    {
                        chars.next();
                    }
                }
                _ => out.push('$'),
            }
        }
        out
    }

    fn request_inline_completion(&mut self, cx: &mut commands::Context) {
        let config = cx.editor.config();
        if !config.inline_completion.enable || cx.editor.mode != Mode::Insert {
            self.clear_inline_completion();
            return;
        }
        if self.completion.is_some() {
            self.clear_inline_completion();
            return;
        }

        let (view, doc) = helix_view::current_ref!(cx.editor);
        if doc.active_snippet.is_some() {
            self.clear_inline_completion();
            return;
        }
        let doc_id = doc.id();
        let view_id = view.id;
        let version = doc.version();
        let text = doc.text().slice(..);
        let cursor = doc.selection(view.id).primary().cursor(text);
        if self.inline_completion_last_request == Some((doc_id, version, cursor)) {
            return;
        }
        self.inline_completion_last_request = Some((doc_id, version, cursor));
        if self.inline_completion.as_ref().is_some_and(|state| {
            state.doc_id != doc_id || state.version != version || state.cursor != cursor
        }) {
            self.clear_inline_completion();
        }

        // User-defined snippets take precedence over LSP suggestions.
        let line = text.char_to_line(cursor);
        let line_start = text.line_to_char(line);
        let typed = text.slice(line_start..cursor).to_string();
        if let Some(snippet) = config
            .inline_completion
            .snippets
            .iter()
            .find(|snippet| !snippet.prefix.is_empty() && typed.ends_with(&snippet.prefix))
        {
            let start = cursor.saturating_sub(snippet.prefix.chars().count());
            let display = snippet
                .body
                .strip_prefix(&snippet.prefix)
                .unwrap_or(&snippet.body);
            self.inline_completion = Some(InlineCompletionState {
                doc_id,
                view_id,
                version,
                cursor,
                start,
                end: cursor,
                text: snippet.body.clone(),
                display: Self::font_preview(&Self::snippet_preview(display)),
                snippet: true,
            });
            return;
        }

        let Some(url) = doc.url() else {
            return;
        };
        let identifier = lsp::TextDocumentIdentifier::new(url);
        let ids: Vec<_> = doc
            .language_servers_with_feature(
                helix_core::syntax::config::LanguageServerFeature::InlineCompletion,
            )
            .map(|client| client.id())
            .collect();
        for id in ids {
            let Some(client) = cx.editor.language_servers.get_by_id(id).cloned() else {
                continue;
            };
            let offset_encoding = client.offset_encoding();
            let position = doc.position(view_id, offset_encoding);
            let Some(request) = client.inline_completion(
                identifier.clone(),
                position,
                lsp::InlineCompletionTriggerKind::Automatic,
            ) else {
                continue;
            };
            let generation = self.inline_completion_generation.wrapping_add(1);
            self.inline_completion_generation = generation;
            cx.jobs.spawn(async move {
                let Ok(Some(response)) = request.await else {
                    return Ok(());
                };
                let item = match response {
                    lsp::InlineCompletionResponse::Array(items) => items.into_iter().next(),
                    lsp::InlineCompletionResponse::List(list) => list.items.into_iter().next(),
                };
                let Some(item) = item else {
                    return Ok(());
                };
                crate::job::dispatch(move |editor, compositor| {
                    let Some(view) = compositor.find::<EditorView>() else {
                        return;
                    };
                    view.apply_inline_completion_response(
                        editor,
                        generation,
                        doc_id,
                        view_id,
                        version,
                        cursor,
                        item,
                        offset_encoding,
                    );
                })
                .await;
                Ok(())
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_inline_completion_response(
        &mut self,
        editor: &mut Editor,
        generation: u64,
        doc_id: DocumentId,
        view_id: ViewId,
        version: i32,
        cursor: usize,
        item: lsp::InlineCompletionItem,
        offset_encoding: helix_lsp::OffsetEncoding,
    ) {
        if generation != self.inline_completion_generation || self.inline_completion.is_some() {
            return;
        }
        let Some(doc) = editor.documents.get(&doc_id) else {
            return;
        };
        if doc.version() != version || view_id != helix_view::view!(editor).id {
            return;
        }
        let text = doc.text().slice(..);
        let current_cursor = doc.selection(view_id).primary().cursor(text);
        if current_cursor != cursor {
            return;
        }
        let (start, end) = match item.range {
            Some(range) => {
                let (Some(start), Some(end)) = (
                    helix_lsp::util::lsp_pos_to_pos(doc.text(), range.start, offset_encoding),
                    helix_lsp::util::lsp_pos_to_pos(doc.text(), range.end, offset_encoding),
                ) else {
                    return;
                };
                (start, end)
            }
            None => (cursor, cursor),
        };
        if start > end || end > text.len_chars() {
            return;
        }
        let typed = text.slice(start..cursor).to_string();
        let snippet = item.insert_text_format == Some(lsp::InsertTextFormat::SNIPPET);
        let display_source = item.filter_text.unwrap_or_else(|| {
            if snippet {
                Self::snippet_preview(&item.insert_text)
            } else {
                item.insert_text.clone()
            }
        });
        let display = display_source
            .strip_prefix(&typed)
            .unwrap_or(&display_source);
        self.inline_completion = Some(InlineCompletionState {
            doc_id,
            view_id,
            version,
            cursor,
            start,
            end,
            text: item.insert_text,
            display: Self::font_preview(&Self::snippet_preview(display)),
            snippet,
        });
        editor.needs_redraw = true;
    }

    fn focus_view(&mut self, editor: &mut Editor, view_id: ViewId) {
        // Clear the completion first: `focus` commits the old view's changes, which
        // invalidates the completion's savepoint.
        if editor.tree.focus != view_id {
            self.clear_completion(editor);
        }
        editor.focus(view_id);
    }

    pub fn handle_idle_timeout(&mut self, cx: &mut commands::Context) -> EventResult {
        self.sidebar.handle_idle_timeout(cx);
        commands::lsp::update_code_lenses(cx);

        let doc_id = {
            let (view, _doc) = helix_view::current_ref!(cx.editor);
            view.doc
        };
        let needs_prompt = cx
            .editor
            .reload_conflict(doc_id)
            .is_some_and(|conflict| !conflict.notified);
        if needs_prompt {
            cx.editor.mark_reload_conflict_notified(doc_id);
            let prompt = crate::ui::ReloadConflictPrompt::new(doc_id);
            return EventResult::Consumed(Some(Box::new(move |compositor, _| {
                compositor.push(Box::new(prompt));
            })));
        }

        commands::compute_inlay_hints_for_all_views(cx.editor, cx.jobs);
        self.request_inline_completion(cx);

        EventResult::Ignored(None)
    }
}

/// Whether the focused doc's workspace is in restricted mode and running `trust` would
/// change something visible at the workspace level.
fn workspace_trust_indicator_visible(editor: &Editor) -> bool {
    let (_, doc) = helix_view::current_ref!(editor);
    editor
        .workspace_trust
        .restricted_for_doc(doc.workspace_root(), doc.servers_to_load())
}

impl EditorView {
    /// must be called whenever the editor processed input that
    /// is not a `KeyEvent`. In these cases any pending keys/on next
    /// key callbacks must be canceled.
    fn handle_non_key_input(&mut self, cxt: &mut commands::Context) {
        cxt.editor.status_msg = None;
        cxt.editor.reset_idle_timer();
        // HACKS: create a fake key event that will never trigger any actual map
        // and therefore simply acts as "dismiss"
        let null_key_event = KeyEvent {
            code: KeyCode::Null,
            modifiers: KeyModifiers::empty(),
        };
        // dismiss any pending keys
        if let Some((on_next_key, _)) = self.on_next_key.take() {
            on_next_key(cxt, null_key_event);
        }
        self.handle_keymap_event(cxt.editor.mode, cxt, null_key_event);
        self.pseudo_pending.clear();
    }

    fn handle_mouse_event(
        &mut self,
        event: &MouseEvent,
        cxt: &mut commands::Context,
    ) -> EventResult {
        if event.kind != MouseEventKind::Moved {
            self.handle_non_key_input(cxt)
        }
        self.clear_inline_completion();

        let config = cxt.editor.config();
        let MouseEvent {
            kind,
            row,
            column,
            modifiers,
            ..
        } = *event;

        if matches!(kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
            && self.sidebar.handle_mouse_scroll(event, cxt.editor)
        {
            return EventResult::Consumed(None);
        }

        let pos_and_view = |editor: &Editor, row, column, ignore_virtual_text| {
            editor.tree.views().find_map(|(view, _focus)| {
                view.pos_at_screen_coords(
                    &editor.documents[&view.doc],
                    row,
                    column,
                    ignore_virtual_text,
                )
                .map(|pos| (pos, view.id))
            })
        };

        let view_at_screen = |editor: &Editor, row, column| {
            editor.tree.views().find_map(|(view, _focus)| {
                (column >= view.area.x
                    && column < view.area.right()
                    && row >= view.area.y
                    && row < view.area.bottom())
                .then_some(view.id)
            })
        };

        let gutter_coords_and_view = |editor: &Editor, row, column| {
            editor.tree.views().find_map(|(view, _focus)| {
                view.gutter_coords_at_screen_coords(row, column)
                    .map(|coords| (coords, view.id))
            })
        };

        if matches!(kind, MouseEventKind::Down(MouseButton::Left))
            && !cxt.editor.sidebar.search_modal
        {
            if let Some(doc_id) = self.bufferline_hits.iter().find_map(|(area, doc_id)| {
                super::scroll::contains(*area, column, row).then_some(*doc_id)
            }) {
                cxt.editor.sidebar.focus = helix_view::sidebar::SidebarFocus::Editor;
                if cxt.editor.documents.contains_key(&doc_id) && view!(cxt.editor).doc != doc_id {
                    cxt.editor
                        .switch(doc_id, helix_view::editor::Action::Replace);
                }
                cxt.editor.needs_redraw = true;
                return EventResult::Consumed(None);
            }
        }

        let focus_only = config.mouse.is_navigation();
        if focus_only && matches!(kind, MouseEventKind::Down(MouseButton::Left)) {
            if self.sidebar.handle_mouse_focus(event, cxt.editor) {
                return EventResult::Consumed(None);
            }
            if cxt.editor.sidebar.search_modal {
                return EventResult::Consumed(None);
            }

            cxt.editor.sidebar.focus = helix_view::sidebar::SidebarFocus::Editor;
            if let Some(view_id) = view_at_screen(cxt.editor, row, column) {
                self.focus_view(cxt.editor, view_id);
            }
            if let Some((pos, view_id)) = pos_and_view(cxt.editor, row, column, true) {
                self.focus_view(cxt.editor, view_id);
                let doc_id = view!(cxt.editor, view_id).doc;
                let doc = doc_mut!(cxt.editor, &doc_id);
                doc.set_selection(view_id, Selection::point(pos));
                cxt.editor.ensure_cursor_in_view(view_id);
            }
            return EventResult::Consumed(None);
        }

        // Only the code area participates in mouse selection. Mouse activity
        // over the tree/search sidebar is swallowed so drags cannot create a
        // selection from the pane into the buffer.
        let code_area = cxt
            .editor
            .tree
            .views()
            .find_map(|(view, focused)| focused.then_some(view.area))
            .or_else(|| cxt.editor.tree.views().next().map(|(view, _)| view.area));
        if let Some(area) = code_area {
            let inside =
                column >= area.x && column < area.right() && row >= area.y && row < area.bottom();
            if !inside {
                return EventResult::Consumed(None);
            }
        }

        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let editor = &mut cxt.editor;
                editor.sidebar.focus = helix_view::sidebar::SidebarFocus::Editor;

                if let Some((pos, view_id)) = pos_and_view(editor, row, column, true) {
                    self.focus_view(editor, view_id);
                    editor.sidebar.focus = helix_view::sidebar::SidebarFocus::Editor;

                    let doc = doc_mut!(editor, &view!(editor, view_id).doc);

                    if modifiers == KeyModifiers::ALT {
                        let selection = doc.selection(view_id).clone();
                        doc.set_selection(view_id, selection.push(Range::point(pos)));
                    } else if editor.mode == Mode::Select {
                        // Discards non-primary selections for consistent UX with normal mode
                        let primary = doc.selection(view_id).primary().put_cursor(
                            doc.text().slice(..),
                            pos,
                            true,
                        );
                        editor.mouse_down_range = Some(primary);
                        doc.set_selection(view_id, Selection::single(primary.anchor, primary.head));
                    } else {
                        doc.set_selection(view_id, Selection::point(pos));
                    }

                    editor.ensure_cursor_in_view(view_id);

                    return EventResult::Consumed(None);
                }

                if let Some((coords, view_id)) = gutter_coords_and_view(editor, row, column) {
                    self.focus_view(editor, view_id);

                    let (view, doc) = current!(cxt.editor);

                    let Some(path) = doc.path().map(ToOwned::to_owned) else {
                        return EventResult::Ignored(None);
                    };

                    if let Some(char_idx) =
                        view.pos_at_visual_coords(doc, coords.row as u16, coords.col as u16, true)
                    {
                        let line = doc.text().char_to_line(char_idx);
                        commands::dap_toggle_breakpoint_impl(cxt, path, line);
                        return EventResult::Consumed(None);
                    }
                }

                EventResult::Ignored(None)
            }

            MouseEventKind::Drag(MouseButton::Left) => {
                let (view, doc) = current!(cxt.editor);

                let pos = match view.pos_at_screen_coords(doc, row, column, true) {
                    Some(pos) => pos,
                    None => return EventResult::Ignored(None),
                };

                let mut selection = doc.selection(view.id).clone();
                let primary = selection.primary_mut();
                *primary = primary.put_cursor(doc.text().slice(..), pos, true);
                doc.set_selection(view.id, selection);
                let view_id = view.id;
                cxt.editor.ensure_cursor_in_view(view_id);
                EventResult::Consumed(None)
            }

            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let current_view = cxt.editor.tree.focus;

                let direction = match event.kind {
                    MouseEventKind::ScrollUp => Direction::Backward,
                    MouseEventKind::ScrollDown => Direction::Forward,
                    _ => unreachable!(),
                };

                match pos_and_view(cxt.editor, row, column, false) {
                    Some((_, view_id)) => cxt.editor.tree.focus = view_id,
                    None => return EventResult::Ignored(None),
                }

                let max_lines = config.scroll_lines.unsigned_abs();
                let Some(delta) = super::scroll::wheel_delta(event.kind, max_lines) else {
                    return EventResult::Ignored(None);
                };
                let step =
                    self.scroll_accel
                        .step(delta.signum(), max_lines, std::time::Instant::now());
                if step != 0 {
                    commands::scroll(cxt, step.unsigned_abs(), direction, false);
                }

                cxt.editor.tree.focus = current_view;
                cxt.editor.ensure_cursor_in_view(current_view);

                EventResult::Consumed(None)
            }

            MouseEventKind::Up(MouseButton::Left) => {
                if !config.middle_click_paste {
                    return EventResult::Ignored(None);
                }

                let (view, doc) = current!(cxt.editor);

                let should_yank = match cxt.editor.mouse_down_range.take() {
                    Some(down_range) => doc.selection(view.id).primary() != down_range,
                    None => {
                        // This should not happen under normal cases. We fall back to the original
                        // behavior of yanking on non-single-char selections.
                        doc.selection(view.id)
                            .primary()
                            .slice(doc.text().slice(..))
                            .len_chars()
                            > 1
                    }
                };

                if should_yank {
                    commands::yank_main_selection_to_register(
                        cxt.editor,
                        config.mouse_yank_register,
                    );
                    EventResult::Consumed(None)
                } else {
                    EventResult::Ignored(None)
                }
            }

            MouseEventKind::Up(MouseButton::Right) => {
                if let Some((pos, view_id)) = gutter_coords_and_view(cxt.editor, row, column) {
                    self.focus_view(cxt.editor, view_id);

                    if let Some((pos, _)) = pos_and_view(cxt.editor, row, column, true) {
                        doc_mut!(cxt.editor).set_selection(view_id, Selection::point(pos));
                    } else {
                        let (view, doc) = current!(cxt.editor);

                        if let Some(pos) = view.pos_at_visual_coords(doc, pos.row as u16, 0, true) {
                            doc.set_selection(view_id, Selection::point(pos));
                            match modifiers {
                                KeyModifiers::ALT => {
                                    commands::MappableCommand::dap_edit_log.execute(cxt)
                                }
                                _ => commands::MappableCommand::dap_edit_condition.execute(cxt),
                            };
                        }
                    }

                    cxt.editor.ensure_cursor_in_view(view_id);
                    return EventResult::Consumed(None);
                }
                EventResult::Ignored(None)
            }

            MouseEventKind::Up(MouseButton::Middle) => {
                let editor = &mut cxt.editor;
                if !config.middle_click_paste {
                    return EventResult::Ignored(None);
                }

                if modifiers == KeyModifiers::ALT {
                    commands::replace_selections_with_register(
                        cxt.editor,
                        config.mouse_yank_register,
                        cxt.count(),
                    );

                    return EventResult::Consumed(None);
                }

                if let Some((pos, view_id)) = pos_and_view(editor, row, column, true) {
                    let doc = doc_mut!(editor, &view!(editor, view_id).doc);
                    doc.set_selection(view_id, Selection::point(pos));
                    self.focus_view(cxt.editor, view_id);

                    commands::paste(
                        cxt.editor,
                        config.mouse_yank_register,
                        commands::Paste::Before,
                        cxt.count(),
                    );

                    return EventResult::Consumed(None);
                }

                EventResult::Ignored(None)
            }

            _ => EventResult::Ignored(None),
        }
    }
    fn on_next_key(
        &mut self,
        kind: OnKeyCallbackKind,
        ctx: &mut commands::Context,
        event: KeyEvent,
    ) -> bool {
        if let Some((on_next_key, kind_)) = self.on_next_key.take() {
            if kind == kind_ {
                on_next_key(ctx, event);
                true
            } else {
                self.on_next_key = Some((on_next_key, kind_));
                false
            }
        } else {
            false
        }
    }
}

impl Component for EditorView {
    fn handle_event(
        &mut self,
        event: &Event,
        context: &mut crate::compositor::Context,
    ) -> EventResult {
        let mut cx = commands::Context {
            editor: context.editor,
            count: None,
            register: None,
            callback: Vec::new(),
            on_next_key_callback: None,
            jobs: context.jobs,
        };

        match event {
            Event::Paste(contents) => {
                // Global search is modal: paste belongs in its active input,
                // not in the document underneath.
                if cx.editor.sidebar.search_modal {
                    return self.sidebar.handle_search_modal(event, &mut cx);
                }
                self.handle_non_key_input(&mut cx);
                cx.count = cx.editor.count;
                commands::paste_bracketed_value(&mut cx, contents.clone());
                cx.editor.count = None;

                let config = cx.editor.config();
                let mode = cx.editor.mode();
                let (view, doc) = current!(cx.editor);
                view.ensure_cursor_in_view(doc, config.scrolloff);

                // Store a history state if not in insert mode. Otherwise wait till we exit insert
                // to include any edits to the paste in the history state.
                if mode != Mode::Insert {
                    doc.append_changes_to_history(view);
                }

                EventResult::Consumed(None)
            }
            Event::Resize(_width, _height) => {
                // Ignore this event, we handle resizing just before rendering to screen.
                // Handling it here but not re-rendering will cause flashing
                EventResult::Consumed(None)
            }
            Event::Key(mut key) => {
                cx.editor.reset_idle_timer();
                canonicalize_key(&mut key);

                // clear status
                cx.editor.status_msg = None;

                if cx.editor.sidebar.search_modal {
                    // Esc first dismisses the options hint, then the search
                    // window. Let the search pane handle Esc while its hint is
                    // open.
                    if key.code == KeyCode::Esc
                        && !self.sidebar.search_options_open()
                        && !self.sidebar.search_editing()
                        && !self.sidebar.search_preview_open()
                    {
                        cx.editor.sidebar.search_modal = false;
                        cx.editor.sidebar.focus = helix_view::sidebar::SidebarFocus::Editor;
                        cx.editor.needs_redraw = true;
                        return EventResult::Consumed(None);
                    }
                    return self.sidebar.handle_search_modal(event, &mut cx);
                }

                if cx.editor.sidebar.focus == helix_view::sidebar::SidebarFocus::Sidebar
                    && cx.editor.sidebar.mode != helix_view::sidebar::SidebarMode::Hidden
                    && self.keymaps.pending().is_empty()
                {
                    cx.editor.reset_idle_timer();
                    let result = self.sidebar.handle_event(event, &mut cx);
                    let callbacks = take(&mut cx.callback);
                    if callbacks.is_empty() {
                        match result {
                            EventResult::Consumed(callback) => {
                                return EventResult::Consumed(callback)
                            }
                            // Global Ctrl/Alt chords fall through to the normal
                            // keymap (file picker, user bindings, etc.).
                            EventResult::Ignored(None) => {}
                            EventResult::Ignored(callback) => {
                                return EventResult::Consumed(callback)
                            }
                        }
                    } else {
                        let sidebar_callback = match result {
                            EventResult::Consumed(callback) => callback,
                            EventResult::Ignored(callback) => callback,
                        };
                        return EventResult::Consumed(Some(Box::new(move |compositor, cx| {
                            for callback in callbacks {
                                callback(compositor, cx);
                            }
                            if let Some(callback) = sidebar_callback {
                                callback(compositor, cx);
                            }
                        })));
                    }
                }

                let mode = cx.editor.mode();

                if !self.on_next_key(OnKeyCallbackKind::PseudoPending, &mut cx, key) {
                    match mode {
                        Mode::Insert => {
                            // let completion swallow the event if necessary
                            let mut consumed = false;
                            if let Some(completion) = &mut self.completion {
                                let res = {
                                    // use a fake context here
                                    let mut cx = Context {
                                        editor: cx.editor,
                                        jobs: cx.jobs,
                                        scroll: None,
                                    };

                                    if let EventResult::Consumed(callback) =
                                        completion.handle_event(event, &mut cx)
                                    {
                                        consumed = true;
                                        Some(callback)
                                    } else if let EventResult::Consumed(callback) =
                                        completion.handle_event(&Event::Key(key!(Enter)), &mut cx)
                                    {
                                        Some(callback)
                                    } else {
                                        None
                                    }
                                };

                                if let Some(callback) = res {
                                    if callback.is_some() {
                                        // assume close_fn
                                        if let Some(cb) = self.clear_completion(cx.editor) {
                                            if consumed {
                                                cx.on_next_key_callback =
                                                    Some((cb, OnKeyCallbackKind::Fallback))
                                            } else {
                                                self.on_next_key =
                                                    Some((cb, OnKeyCallbackKind::Fallback));
                                            }
                                        }
                                    }
                                }
                            }

                            // if completion didn't take the event, we pass it onto commands
                            if !consumed {
                                self.insert_mode(&mut cx, key);

                                // record last_insert key
                                self.last_insert.1.push(InsertEvent::Key(key));
                            }
                        }
                        mode => self.command_mode(mode, &mut cx, key),
                    }
                }

                self.on_next_key = cx.on_next_key_callback.take();
                match self.on_next_key {
                    Some((_, OnKeyCallbackKind::PseudoPending)) => self.pseudo_pending.push(key),
                    _ => self.pseudo_pending.clear(),
                }

                // appease borrowck
                let callbacks = take(&mut cx.callback);

                // if the command consumed the last view, skip the render.
                // on the next loop cycle the Application will then terminate.
                if cx.editor.should_close() {
                    return EventResult::Ignored(None);
                }

                let config = cx.editor.config();
                let mode = cx.editor.mode();
                let (view, doc) = current!(cx.editor);

                view.ensure_cursor_in_view(doc, config.scrolloff);

                // Store a history state if not in insert mode. This also takes care of
                // committing changes when leaving insert mode.
                if mode != Mode::Insert {
                    doc.append_changes_to_history(view);
                }
                let callback = if callbacks.is_empty() {
                    None
                } else {
                    let callback: crate::compositor::Callback = Box::new(move |compositor, cx| {
                        for callback in callbacks {
                            callback(compositor, cx)
                        }
                    });
                    Some(callback)
                };

                EventResult::Consumed(callback)
            }

            Event::Mouse(event) => self.handle_mouse_event(event, &mut cx),
            Event::IdleTimeout => self.handle_idle_timeout(&mut cx),
            Event::FocusGained => {
                self.terminal_focused = true;
                EventResult::Consumed(None)
            }
            Event::FocusLost => {
                if context.editor.config().auto_save.focus_lost {
                    let options = commands::WriteAllOptions {
                        force: false,
                        write_scratch: false,
                        auto_format: false,
                        code_actions: false,
                    };
                    if let Err(e) = commands::typed::write_all_impl(context, options) {
                        context.editor.set_error(format!("{}", e));
                    }
                }
                self.terminal_focused = false;
                EventResult::Consumed(None)
            }
        }
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, cx: &mut Context) {
        // clear with background color
        surface.set_style(area, cx.editor.theme.get("ui.background"));

        // Gutter width is computed during layout, before rendering, so keep
        // each view's cached line-number mode in sync with the editor config.
        let line_number = cx.editor.config().line_number;
        for (view, _) in cx.editor.tree.views_mut() {
            view.line_number = line_number;
        }

        let config = cx.editor.config();

        // check if bufferline should be rendered
        use helix_view::editor::BufferLine;
        let visible_document_count = cx
            .editor
            .documents()
            .filter(|doc| !doc.is_pristine_scratch())
            .count();
        let use_bufferline = cx.editor.bufferline_visible
            && visible_document_count > 0
            && match config.bufferline {
                BufferLine::Always => true,
                BufferLine::Multiple if visible_document_count > 1 => true,
                _ => false,
            };

        // Layout:
        //   [panes][buffer tabs]
        //   [panes][code]
        //   [command / error line spanning the full width]
        //   [powerline spanning the full width]
        let powerline_area = area.clip_top(area.height.saturating_sub(1));
        let commandline_area = area.clip_top(area.height.saturating_sub(2)).with_height(1);
        let page_area = area.clip_bottom(2);
        let commandline_y = commandline_area.y;
        let sidebar_width = cx.editor.sidebar.visible_width(area.width, &config.sidebar);
        let editor_full = if sidebar_width > 0 {
            let sidebar_area = page_area.with_width(sidebar_width);
            self.sidebar.ensure_init(cx.editor);
            self.sidebar.render(sidebar_area, surface, cx);
            page_area.clip_left(sidebar_width)
        } else {
            self.sidebar.clear_area();
            if cx.editor.sidebar.focus == helix_view::sidebar::SidebarFocus::Sidebar {
                cx.editor.sidebar.focus = helix_view::sidebar::SidebarFocus::Editor;
            }
            page_area
        };

        // Reserve the top rows for buffer tabs and the breadcrumb bar.
        let mut code_area = editor_full;
        if use_bufferline {
            code_area = code_area.clip_top(2);
        }

        // if the terminal size suddenly changed, we need to trigger a resize
        cx.editor.resize(code_area);

        if use_bufferline {
            self.bufferline_hits =
                Self::render_bufferline(cx.editor, editor_full.with_height(1), surface);
            Self::render_breadcrumbs(cx.editor, editor_full.clip_top(1).with_height(1), surface);
        } else {
            self.bufferline_hits.clear();
        }

        for (view, is_focused) in cx.editor.tree.views() {
            let doc = cx.editor.document(view.doc).unwrap();
            self.render_view(cx.editor, doc, view, code_area, surface, is_focused);
        }

        // The powerline spans the full width, including the sidebar. It shows
        // the focused view's state and belongs to the page, not an individual
        // split.
        if let Some(view) = cx.editor.tree.try_get(cx.editor.tree.focus) {
            let doc = cx.editor.document(view.doc).unwrap();
            let mut context =
                statusline::RenderContext::new(cx.editor, doc, view, true, &self.spinners);
            statusline::render(&mut context, powerline_area, surface);
        }

        let key_width = 15u16; // for showing pending keys
        let mut status_msg_width = 0;

        // render status msg
        if let Some((status_msg, severity)) = &cx.editor.status_msg {
            status_msg_width = status_msg.width();
            use helix_view::editor::Severity;
            let style = if *severity == Severity::Error {
                cx.editor.theme.get("error")
            } else {
                cx.editor.theme.get("ui.text")
            };

            surface.set_stringn(
                commandline_area.x,
                commandline_y,
                status_msg,
                commandline_area.width as usize,
                style,
            );
        } else {
            let hint = if cx.editor.sidebar.focus == helix_view::sidebar::SidebarFocus::Sidebar
                && cx.editor.sidebar.mode == helix_view::sidebar::SidebarMode::Files
            {
                if cx.editor.sidebar.tree_search_active || !cx.editor.sidebar.tree_filter.is_empty()
                {
                    " Press Esc to cancel search, Esc again to return to the editor"
                } else {
                    " Press Esc to return to the editor"
                }
            } else {
                " Type : to run a command"
            };
            surface.set_stringn(
                commandline_area.x,
                commandline_y,
                hint,
                commandline_area.width as usize,
                cx.editor
                    .theme
                    .try_get_exact("ui.linenr")
                    .or_else(|| cx.editor.theme.try_get_exact("ui.text.inactive"))
                    .unwrap_or_default(),
            );
        }

        if area.width.saturating_sub(status_msg_width as u16) > key_width {
            let mut disp = String::new();
            if let Some(count) = cx.editor.count {
                disp.push_str(&count.to_string())
            }
            for key in self.keymaps.pending() {
                disp.push_str(&key.key_sequence_format());
            }
            for key in &self.pseudo_pending {
                disp.push_str(&key.key_sequence_format());
            }
            let style = cx.editor.theme.get("ui.text");
            let macro_width = if cx.editor.macro_recording.is_some() {
                3
            } else {
                0
            };
            let restricted = workspace_trust_indicator_visible(cx.editor);
            let trust_width = if restricted { 3 } else { 0 };
            surface.set_string(
                area.x
                    + area
                        .width
                        .saturating_sub(key_width + macro_width + trust_width),
                commandline_y,
                disp.get(disp.len().saturating_sub(key_width as usize)..)
                    .unwrap_or(&disp),
                style,
            );
            if restricted {
                let style = style
                    .fg(helix_view::graphics::Color::Yellow)
                    .add_modifier(Modifier::BOLD);
                surface.set_string(
                    area.x
                        .saturating_add(area.width.saturating_sub(3 + macro_width)),
                    commandline_y,
                    "[⚠]",
                    style,
                );
            }
            if let Some((reg, _)) = cx.editor.macro_recording {
                let disp = format!("[{}]", reg);
                let style = style
                    .fg(helix_view::graphics::Color::Yellow)
                    .add_modifier(Modifier::BOLD);
                surface.set_string(
                    area.x + area.width.saturating_sub(3),
                    commandline_y,
                    &disp,
                    style,
                );
            }
        }

        if let Some(completion) = self.completion.as_mut() {
            completion.render(area, surface, cx);
        }

        if cx.editor.sidebar.search_modal {
            self.sidebar.render_search_modal(area, surface, cx);
        }

        // Render the which-key/info popup last so the global-search window
        // cannot cover it. This matters for the Space options hint inside the
        // search modal.
        if config.auto_info {
            if let Some(mut info) = cx.editor.autoinfo.take() {
                info.render(area, surface, cx);
                cx.editor.autoinfo = Some(info)
            }
        }
    }

    fn cursor(&self, _area: Rect, editor: &Editor) -> (Option<Position>, CursorKind) {
        if editor.sidebar.search_modal
            || editor.sidebar.focus == helix_view::sidebar::SidebarFocus::Sidebar
        {
            return match self.sidebar.cursor(editor) {
                Some((pos, kind)) => (Some(pos), kind),
                None => (None, CursorKind::Hidden),
            };
        }
        match editor.cursor() {
            // all block cursors are drawn manually
            (pos, CursorKind::Block) => {
                if self.terminal_focused {
                    (pos, CursorKind::Hidden)
                } else {
                    // use terminal cursor when terminal loses focus
                    (pos, CursorKind::Underline)
                }
            }
            cursor => cursor,
        }
    }
}

fn canonicalize_key(key: &mut KeyEvent) {
    if let KeyEvent {
        code: KeyCode::Char(_),
        modifiers: _,
    } = key
    {
        key.modifiers.remove(KeyModifiers::SHIFT)
    }
}

#[cfg(test)]
mod inline_completion_tests {
    use super::EditorView;

    #[test]
    fn snippet_preview_strips_tabstops_and_placeholders() {
        assert_eq!(
            EditorView::snippet_preview("fn ${1:name}(${2:arg}) { $0 }"),
            "fn name(arg) {  }"
        );
        assert_eq!(EditorView::snippet_preview("$TM_FILENAME"), "");
        assert_eq!(EditorView::snippet_preview(r"\$literal"), "$literal");
    }
}
