//! The root of a window: its tabs, each a document and its view, and the commands of the window,
//! which act on the window or on the document of the active tab whatever has the focus.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, Context, DragMoveEvent, Entity, EntityId, ExternalPaths, FocusHandle, Focusable,
    MouseButton, MouseDownEvent, MouseUpEvent, PathPromptOptions, Pixels, Point, PromptButton, PromptLevel, Render,
    ScrollHandle, SharedString, Subscription, Task, Window, WindowBounds, WindowHandle, WindowId, canvas, div,
    prelude::*, px, rgb,
};
use migpad_core::document::{
    Change, Document, EditError, Fingerprint, Follower, Format, OpenAs, OpenError, Opened, open,
};
use migpad_core::encoding::Encoding;
use migpad_core::history::Selection;
use migpad_core::line_ending::LineEnding;
use migpad_core::state::TabState;
use migpad_core::state::session::{Rect, WindowMode, WindowState};
use migpad_core::text::TextStore;
use migpad_editor::{ContextMenuEvent, EditorSettings, EditorView};
use migpad_ui::markdown::PreviewEvent;
use migpad_ui::notification::NotificationBar;
use migpad_ui::print::{PrintStyle, Source};
use migpad_ui::{
    Button, ContextMenu, DraggedTab, ItemSpec, MarkdownPreview, MenuBar, Segmented, TabBar, TabInfo, theme,
};

use crate::commands::{self, Registry, refresh_menus};
use crate::find::FindBar;
use crate::go_to::{self, GoToBar};
use crate::journals;
use crate::keys;
use crate::modules::file::{
    CloseOtherTabs, CloseTabAt, CloseTabsToRight, CopyTabPath, FollowTabAt, NewTab, PinTabAt, RevealTabFile, UnpinTabAt,
};
use crate::modules::format;
use crate::modules::view::ToggleMarkdownPreview;
use crate::notices::{self, Notice, NoticeAction, Topic};
use crate::recent;
use crate::session;
use crate::settings;
use crate::status::{self, COUNT_STEP, Loading, SelectionCount, count_chars};
use crate::strings::{Key, fill, mnemonic, tr};
use crate::tabs::Tabs;
use crate::view_options;
use crate::windows::{self, Closed, ClosedTab, ForTab, Opening, Reopening, TabDrop};

/// The dialog of the system that opens files: several at once.
pub fn open_options() -> PathPromptOptions {
    PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some(tr(Key::FileOpenButton).into()) }
}

/// How often the status bar shows how far a file has loaded.
const PROGRESS_TICK: Duration = Duration::from_millis(100);

/// How often a file followed is looked at.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(500);

/// How many looks in a row may fail to read a file followed — the program that writes it may hold
/// it for a moment — and how many times reading it again may fail, before it is not followed.
const FAILED_LOOKS: u32 = 20;
const FAILED_RELOADS: u32 = 3;

/// What follows the file of a tab, from where its document has it.
enum Followed {
    File(Follower),
    /// The file is loading or being read again: it is looked at once it has been.
    Wait(Option<Follower>),
    /// The tab does not follow it any more, or is gone.
    Stop,
}

/// What the view of a file that is loading is to do once it has loaded, and its selection when
/// that was asked: if the selection has moved since — the user has clicked or pressed keys — the
/// user has gone elsewhere, and it is not done.
#[derive(Clone, Copy)]
struct Pending<T> {
    what: T,
    since: Selection,
}

impl<T: Copy> Pending<T> {
    fn new(what: T, editor: &Entity<EditorView>, cx: &App) -> Self {
        Pending { what, since: editor.read(cx).selection() }
    }

    /// What is to be done, unless the selection of `editor` has moved.
    fn still(&self, editor: &Entity<EditorView>, cx: &App) -> Option<T> {
        (editor.read(cx).selection() == self.since).then_some(self.what)
    }
}

/// A document in a tab of the window, and its view.
pub struct Tab {
    pub document: Entity<Document>,
    pub editor: Entity<EditorView>,
    /// The number of an untitled document: "Untitled", "Untitled 2"…
    untitled: Option<u32>,
    /// How far the file has loaded, while it is loading.
    loading: Option<Loading>,
    /// Where the view puts the selection once the file has loaded: that of a reopened tab, which
    /// the beginning shown while loading may not reach.
    pending_selection: Option<Pending<Selection>>,
    /// Where the caret goes once the file has loaded: a line and a column, from zero, that the
    /// command line or Go to Line gave, beyond the beginning shown while loading.
    pending_place: Option<Pending<(usize, usize)>>,
    /// Whether the caret goes to the end once the file has loaded or been read again — the tab
    /// follows it — and whether the view goes with it.
    pending_end: Option<Pending<bool>>,
    /// Notifications over the text, each with its number in the window.
    notices: Vec<(u64, Notice)>,
    /// Whether its changes are to be dropped: the question on closing it was answered so.
    discarded: bool,
    /// Whether the text was checked for bytes lost in reading: once it is loaded.
    losses_checked: bool,
    /// Flushes the journal to the disk a moment after the last edit.
    journal_sync: Option<Task<()>>,
    /// Whether the tab is pinned: it does not close and stays across restarts.
    pub pinned: bool,
    /// Whether its file is not there any more: another program removed it.
    missing: bool,
    /// Whether the encoding of its file was chosen by hand rather than guessed: reading the file
    /// again keeps it, and the session remembers it.
    encoding_chosen: bool,
    /// The page of a Markdown document, made once it shows, and whether it shows rather than the
    /// text.
    preview: Option<Entity<MarkdownPreview>>,
    previewing: bool,
    /// Whether the page waits for the file to load to be made.
    preview_pending: bool,
    /// Whether the tab follows its file, as `tail -f` does, and what looks at the file meanwhile.
    following: bool,
    follow: Option<Task<()>>,
    /// Looks in a row that could not read the file followed, and readings of it again that failed.
    failed_looks: u32,
    failed_reloads: u32,
    /// The file as the document has it, if that lacks bytes of it yet: some wait for those after
    /// them, or there is more to read.
    behind: Option<Fingerprint>,
    /// The encoding of the file followed, once its text has told it: the program that writes it
    /// goes on in it, and a log rotated anew, empty or nearly, is read in it again. It is learned
    /// from the text of the file read whole — once loaded, if it is loading.
    follow_encoding: Option<Encoding>,
    learn_on_load: bool,
    /// Whether its file is being read again: what follows it waits.
    reloading: bool,
    _observe: Subscription,
    /// Shows the progress of the loading in the status bar.
    _progress: Option<Task<()>>,
    /// Opens the context menu of the text.
    _context_menu: Subscription,
}

/// What the window shows in its title: the name of the active document, whether it has changes
/// to save, and its file.
#[derive(Clone, Default, PartialEq, Eq)]
struct Title {
    name: String,
    modified: bool,
    path: Option<PathBuf>,
}

pub struct Workspace {
    window_id: WindowId,
    /// The menu bar MigPad draws, on Windows and Linux.
    menu_bar: Option<Entity<MenuBar>>,
    tabs: Tabs<Tab>,
    tab_scroll: ScrollHandle,
    /// Whether the bar of tabs is yet to scroll to the active tab.
    reveal_tab: bool,
    title: Title,
    /// Counts the changes to the documents of the window: counts of selections go stale with them.
    revision: u64,
    selection_count: Option<SelectionCount>,
    /// Whether the window has drawn a frame: what its elements handle is known after that.
    drawn: bool,
    /// The number of the next notification.
    next_notice: u64,
    /// The files dragged over the window from another program, to open once they are dropped.
    dragged_files: Option<Vec<PathBuf>>,
    /// Where a tab of the window was dragged last, in the window.
    tab_dragged_at: Option<Point<Pixels>>,
    /// Whether a question is open over the window: one at a time — a second one would wait behind
    /// it on macOS, and take its place on Linux.
    asking: bool,
    /// Where the window is, for the session: its bounds, how it shows, and its screen.
    place: (Rect, WindowMode, Option<String>),
    /// Compares the files of the documents with the disk, after the window comes back.
    file_check: Option<Task<()>>,
    /// The find bar, once it was opened, and whether it shows.
    find_bar: Option<Entity<FindBar>>,
    find_shown: bool,
    /// The bar of Go to Line, once it was opened, and whether it shows.
    go_to_bar: Option<Entity<GoToBar>>,
    go_to_shown: bool,
    /// The format of the document in view as the menus last showed it: they follow its changes.
    menu_format: Option<(EntityId, Format)>,
    /// The context menu open over the window until it closes, and the view it is of.
    context_menu: Option<(Entity<ContextMenu>, EntityId, Subscription)>,
    /// The printing of the document, while it goes: another Print waits for it.
    printing: Option<crate::print::PrintJob>,
    _subscriptions: Vec<Subscription>,
}

/// What a text the context menu is of can do: its commands are gray where they have nothing to do.
#[derive(Clone, Copy, Debug, Default)]
struct TextState {
    selected: bool,
    /// Not the preview of a file still loading, which takes no edits.
    editable: bool,
    can_undo: bool,
    can_redo: bool,
    empty: bool,
    /// Whether the clipboard has text to paste.
    clipboard: bool,
}

impl TextState {
    /// Whether the command `id` of the context menu has something to do in the text.
    fn can(&self, id: &str) -> bool {
        match id {
            "edit.undo" => self.editable && self.can_undo,
            "edit.redo" => self.editable && self.can_redo,
            "edit.cut" | "edit.delete" => self.editable && self.selected,
            "edit.copy" => self.selected,
            "edit.paste" => self.editable && self.clipboard,
            "edit.select_all" => !self.empty,
            _ => true,
        }
    }
}

/// The answer to "Save the changes?" on closing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveAnswer {
    Save,
    DontSave,
    Cancel,
}

impl Workspace {
    /// A window with one tab.
    pub fn new(first: ForTab, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // The check marks of the menus are those of the document of the active window; the
        // journals of a window that goes to the background reach the disk.
        let activation = cx.observe_window_activation(window, |workspace, window, cx| {
            if window.is_window_active() {
                refresh_menus(cx);
                session::activated(workspace.window_id, cx);
                // Back in the window: other programs may have changed its files meanwhile, and the
                // file of the settings.
                workspace.check_files(cx);
                cx.defer(settings::check_file);
            } else {
                for tab in workspace.tabs.iter() {
                    journals::sync(&tab.document, cx);
                }
            }
        });
        // Colors follow the appearance of the system, unless a theme is chosen.
        let appearance = migpad_ui::theme::follow_system(window, cx);
        // The session knows where the window is.
        let moved = cx.observe_window_bounds(window, |workspace, window, cx| {
            workspace.place = session::place(window, cx);
            workspace.record_session(cx);
        });
        let window_id = window.window_handle().window_id();
        let untitled = Self::untitled_for(&first.document, [], window_id, cx);
        let mut tab =
            Tab::new(first.document, untitled, first.loading, first.encoding_chosen, first.previewing, window, cx);
        tab.pinned = first.pinned;
        let menu_bar = view_options::menu_bar(cx).then(|| Self::make_menu_bar(window, cx));
        let mut workspace = Workspace {
            window_id,
            menu_bar,
            tabs: Tabs::new(tab),
            tab_scroll: ScrollHandle::new(),
            reveal_tab: true,
            title: Title::default(),
            revision: 0,
            selection_count: None,
            drawn: false,
            next_notice: 0,
            dragged_files: None,
            tab_dragged_at: None,
            asking: false,
            place: session::place(window, cx),
            file_check: None,
            find_bar: None,
            find_shown: false,
            go_to_bar: None,
            go_to_shown: false,
            menu_format: None,
            context_menu: None,
            printing: None,
            _subscriptions: vec![activation, appearance, moved],
        };
        workspace.settle(0, first.selection, first.notice, window, cx);
        workspace.send_to(0, first.place, cx);
        if first.following {
            workspace.start_following(0, first.selection.is_none(), window, cx);
        }
        workspace.update_title(window, cx);
        workspace
    }

    pub fn window_id(&self) -> WindowId {
        self.window_id
    }

    /// The view of the document that the commands act on: that of the active tab.
    pub fn editor(&self) -> &Entity<EditorView> {
        &self.tabs.active().editor
    }

    /// Whether the window has drawn a frame.
    pub fn has_drawn(&self) -> bool {
        self.drawn
    }

    /// The menu bar MigPad draws over the tabs, of the menus of the registry.
    fn make_menu_bar(window: &mut Window, cx: &mut Context<Self>) -> Entity<MenuBar> {
        let workspace = cx.weak_entity();
        cx.new(|cx| {
            MenuBar::new(
                move |target, window, cx| {
                    let Some(workspace) = workspace.upgrade() else { return Vec::new() };
                    cx.global::<Registry>().menu_bar(workspace.read(cx), target, window, cx)
                },
                window,
                cx,
            )
        })
    }

    /// Shows the menu bar MigPad draws over the tabs, or hides it: on macOS, View ▸ Menu Bar in
    /// Window. A hidden bar gives the focus it had back to the text.
    pub fn set_menu_bar(&mut self, shown: bool, window: &mut Window, cx: &mut Context<Self>) {
        match (shown, self.menu_bar.is_some()) {
            (true, false) => self.menu_bar = Some(Self::make_menu_bar(window, cx)),
            (false, true) => {
                let had_focus = self.menu_bar.take().is_some_and(|bar| bar.read(cx).is_active());
                if had_focus {
                    self.focus_content(window, cx);
                }
            }
            _ => return,
        }
        cx.notify();
    }

    /// The language of the interface changed: the title of the window and the hints of the fields
    /// of its bars are in the new one.
    pub fn language_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.title = Title::default();
        self.update_title(window, cx);
        if let Some(bar) = &self.find_bar {
            bar.update(cx, |bar, cx| bar.language_changed(cx));
        }
        if let Some(bar) = &self.go_to_bar {
            bar.update(cx, |bar, cx| bar.language_changed(cx));
        }
        cx.notify();
    }

    /// Whether the active tab shows a Markdown document as a page.
    pub fn previewing(&self, cx: &App) -> bool {
        let tab = self.tabs.active();
        tab.previewing && is_markdown(tab.document.read(cx).path.as_deref())
    }

    /// Whether the document of the active tab is Markdown, which shows as a page or as its text.
    pub fn is_markdown(&self, cx: &App) -> bool {
        is_markdown(self.document().read(cx).path.as_deref())
    }

    /// View ▸ Markdown Preview: the Markdown document of the active tab shows as a page, made of its
    /// text as it is now, or as its text.
    pub fn toggle_markdown_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_markdown(cx) {
            return;
        }
        let index = self.tabs.active_index();
        let Some(tab) = self.tabs.get_mut(index) else { return };
        tab.previewing = !tab.previewing;
        let previewing = tab.previewing;
        // The keyboard stays in the find bar if it was there; otherwise it goes to what shows.
        let in_bar = self.find_bar_shown().is_some_and(|bar| bar.read(cx).focused_field(window, cx).is_some());
        if previewing {
            // The page has no text to replace: the row of the replacement hides, the search stays.
            if let Some(bar) = self.find_bar_shown() {
                bar.update(cx, |bar, cx| bar.stop_replacing(cx));
            }
            // Go to Line asks a line of the text, which hides.
            self.hide_go_to_bar(cx);
            self.refresh_preview(index, cx);
        }
        // The count was of what showed before: it is stale in the other mode.
        if let Some(bar) = self.find_bar_shown() {
            bar.update(cx, |bar, cx| bar.reset(cx));
        }
        if in_bar {
            // The field of the replacement may have hidden with the keyboard still on it.
            if let Some(bar) = self.find_bar_shown() {
                bar.update(cx, |bar, cx| bar.focus_query(window, cx));
            }
        } else {
            self.focus_content(window, cx);
        }
        refresh_menus(cx);
        cx.notify();
    }

    /// The active tab shows its text, if it showed its page: what acts on the text shows it.
    pub fn show_text(&mut self, cx: &mut Context<Self>) {
        let index = self.tabs.active_index();
        if let Some(tab) = self.tabs.get_mut(index)
            && std::mem::take(&mut tab.previewing)
        {
            refresh_menus(cx);
            cx.notify();
        }
    }

    /// The page of the active tab, if it shows one.
    pub fn page(&self, cx: &App) -> Option<Entity<MarkdownPreview>> {
        let tab = self.tabs.active();
        self.previewing(cx).then(|| tab.preview.clone()).flatten()
    }

    /// The page of the active tab, if it shows one, made the first time: a search goes through
    /// the text of what the page draws.
    pub fn page_of(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Entity<MarkdownPreview>> {
        if !self.previewing(cx) {
            return None;
        }
        self.preview_of(self.tabs.active_index(), window, cx)
    }

    /// The page of the tab at `index`, if it shows one: made, and its text read, the first time.
    fn preview_of(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<MarkdownPreview>> {
        let tab = self.tabs.get_mut(index)?;
        if !tab.previewing || !is_markdown(tab.document.read(cx).path.as_deref()) {
            return None;
        }
        if let Some(preview) = &tab.preview {
            return Some(preview.clone());
        }
        let preview = new_preview(window, cx);
        self.tabs.get_mut(index)?.preview = Some(preview.clone());
        self.refresh_preview(index, cx);
        Some(preview)
    }

    /// Makes the page of the tab at `index` of its text as it is now, if it shows its Markdown
    /// document as a page; one still loading is made once it has loaded.
    fn refresh_preview(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else { return };
        if !tab.previewing || !is_markdown(tab.document.read(cx).path.as_deref()) {
            return;
        }
        let (Some(preview), document) = (tab.preview.clone(), tab.document.clone()) else { return };
        let pending = !fill_preview(&preview, &document, cx);
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.preview_pending = pending;
        }
    }

    /// Gives the keyboard to what the active tab shows: its page or its text.
    pub fn focus_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.preview_of(self.tabs.active_index(), window, cx) {
            Some(preview) => window.focus(&preview.focus_handle(cx), cx),
            None => window.focus(&self.editor().focus_handle(cx), cx),
        }
    }

    /// Shows the find bar over what the tab shows, made the first time: the search goes through
    /// the text of its page or of its document, whichever shows.
    pub fn show_find_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<FindBar> {
        let workspace = cx.weak_entity();
        let bar = self.find_bar.get_or_insert_with(|| cx.new(|cx| FindBar::new(workspace, window, cx))).clone();
        if !self.find_shown {
            self.find_shown = true;
            cx.notify();
        }
        bar
    }

    /// Hides the find bar; tells whether it showed.
    pub fn hide_find_bar(&mut self, cx: &mut Context<Self>) -> bool {
        let shown = std::mem::take(&mut self.find_shown);
        if shown {
            cx.notify();
        }
        shown
    }

    /// The view that typing goes to: the field of a bar with the focus, or the view of the document.
    pub fn input_target(&self, window: &Window, cx: &App) -> Entity<EditorView> {
        let find = self.find_bar_shown().and_then(|bar| bar.read(cx).focused_field(window, cx));
        let go_to = || self.go_to_bar_shown().and_then(|bar| bar.read(cx).focused_field(window, cx));
        find.or_else(go_to).unwrap_or_else(|| self.editor().clone())
    }

    /// Shows the bar of Go to Line over the text, made the first time; a page shows its text.
    pub fn show_go_to_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<GoToBar> {
        self.show_text(cx);
        let workspace = cx.weak_entity();
        let bar = self.go_to_bar.get_or_insert_with(|| cx.new(|cx| GoToBar::new(workspace, window, cx))).clone();
        if !self.go_to_shown {
            self.go_to_shown = true;
            cx.notify();
        }
        bar
    }

    /// Hides the bar of Go to Line; tells whether it showed.
    pub fn hide_go_to_bar(&mut self, cx: &mut Context<Self>) -> bool {
        let shown = std::mem::take(&mut self.go_to_shown);
        if shown {
            cx.notify();
        }
        shown
    }

    /// The bar of Go to Line, if it shows.
    pub fn go_to_bar_shown(&self) -> Option<&Entity<GoToBar>> {
        self.go_to_bar.as_ref().filter(|_| self.go_to_shown)
    }

    /// Opens the context menu of the text of `target` — a document or a field — as `event` asks:
    /// its commands act there, those with nothing to do there gray.
    pub fn open_context_menu(
        &mut self,
        target: &Entity<EditorView>,
        event: &ContextMenuEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = target.read(cx);
        let doc = view.document().read(cx);
        let selection = view.selection();
        let text = TextState {
            selected: selection.anchor != selection.head,
            editable: !doc.is_preview() && !doc.is_read_only(),
            can_undo: doc.can_undo(),
            can_redo: doc.can_redo(),
            empty: doc.text().is_empty(),
            clipboard: cx.read_from_clipboard().and_then(|item| item.text()).is_some_and(|text| !text.is_empty()),
        };
        let items = cx.global::<Registry>().context_menu(|id| text.can(id));
        self.show_menu(items, event.position, event.keyboard, Some(target.entity_id()), window, cx);
    }

    /// Shows a menu of `items` at `position` in the window, over the text of the view `of` if it
    /// is of one: the menu of the system on macOS, one MigPad draws on Windows and Linux. The
    /// action chosen goes to where the focus is. `keyboard` if a key opened it.
    pub fn show_menu(
        &mut self,
        items: Vec<ItemSpec>,
        position: Point<Pixels>,
        keyboard: bool,
        of: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(target_os = "macos")]
        {
            let _ = (keyboard, of);
            // Once the event that asked for it is handled: the menu runs a loop of its own.
            cx.spawn_in(window, async move |_, cx| {
                let chosen = crate::native_menu::pop_up(&items, position);
                if let Some(action) = chosen.and_then(|path| migpad_ui::action_at(&items, &path)) {
                    let _ = cx.update(|window, cx| window.dispatch_action(action, cx));
                }
            })
            .detach();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let menu = cx.new(|cx| ContextMenu::new(items, position, keyboard, window, cx));
            let closed = cx.subscribe_in(&menu, window, |workspace, _, _: &gpui::DismissEvent, _, cx| {
                workspace.context_menu = None;
                cx.notify();
            });
            self.context_menu = Some((menu, of.unwrap_or(cx.entity_id()), closed));
            cx.notify();
        }
    }

    /// Puts the caret of the tab at `index` at `column` of `line`, both from zero, the tab shown.
    pub fn go_to_place(
        &mut self,
        index: usize,
        line: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate(index, window, cx);
        self.go_to_line(line, column, window, cx);
    }

    /// Puts the caret of the active tab at `column` of `line`, both from zero: at once, or once its
    /// file has loaded if the beginning shown meanwhile does not have that line whole.
    pub fn go_to_line(&mut self, line: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.tabs.active_index();
        let Some(tab) = self.tabs.get_mut(index) else { return };
        // Where the view was to go once the file has loaded, it goes here instead.
        tab.pending_selection = None;
        tab.pending_place = None;
        tab.pending_end = None;
        let doc = tab.document.read(cx);
        if doc.is_preview() && line + 1 >= doc.lines().count() {
            tab.pending_place = Some(Pending::new((line, column), &tab.editor, cx));
            return;
        }
        go_to::go_to(self, line, column, window, cx);
    }

    /// The find bar, if it shows.
    pub fn find_bar_shown(&self) -> Option<&Entity<FindBar>> {
        self.find_bar.as_ref().filter(|_| self.find_shown)
    }

    /// The document of the active tab.
    pub fn document(&self) -> &Entity<Document> {
        &self.tabs.active().document
    }

    /// The documents of the tabs.
    pub fn documents(&self) -> impl Iterator<Item = &Entity<Document>> {
        self.tabs.iter().map(|tab| &tab.document)
    }

    pub fn active_tab(&self) -> usize {
        self.tabs.active_index()
    }

    /// The title of the window: the name of the document of the active tab.
    pub fn title(&self) -> &str {
        &self.title.name
    }

    /// The numbers of the untitled documents of the window.
    pub fn untitled_numbers(&self) -> impl Iterator<Item = u32> + '_ {
        self.tabs.iter().filter_map(|tab| tab.untitled)
    }

    /// The tab of the file at `path`, if the window has it open.
    pub fn find(&self, path: &Path, cx: &App) -> Option<usize> {
        self.tabs
            .position(|tab| tab.document.read(cx).path.as_deref().is_some_and(|open| windows::same_file(open, path)))
    }

    /// The number of a document without a file: the lowest no untitled document of the windows has.
    fn untitled_for(
        document: &Entity<Document>,
        own: impl IntoIterator<Item = u32>,
        window: WindowId,
        cx: &App,
    ) -> Option<u32> {
        document.read(cx).path.is_none().then(|| windows::untitled_number(own, Some(window), cx))
    }

    /// Adds a tab at the end — a pinned one after the pinned tabs — and switches to it. A file
    /// opened into a window whose only tab is an untitled document never used — empty, without
    /// history or notifications, not pinned — takes its place.
    pub fn add_tab(&mut self, tab: ForTab, window: &mut Window, cx: &mut Context<Self>) {
        let unused = self.tabs.len() == 1 && {
            let only = self.tabs.active();
            let doc = only.document.read(cx);
            !only.pinned && doc.path.is_none() && doc.text().is_empty() && !doc.can_undo() && only.notices.is_empty()
        };
        if unused && tab.document.read(cx).path.is_some() {
            let mut replaced =
                Tab::new(tab.document, None, tab.loading, tab.encoding_chosen, tab.previewing, window, cx);
            replaced.pinned = tab.pinned;
            let gone = self.tabs.replace(0, replaced);
            gone.document.update(cx, |doc, _| doc.remove_journal());
            self.settle(0, tab.selection, tab.notice, window, cx);
            self.send_to(0, tab.place, cx);
            if tab.following {
                self.start_following(0, tab.selection.is_none(), window, cx);
            }
            self.reveal_tab = true;
            self.focus_content(window, cx);
            self.update_title(window, cx);
            refresh_menus(cx);
            cx.notify();
            return;
        }
        let numbers: Vec<u32> = self.untitled_numbers().collect();
        let untitled = Self::untitled_for(&tab.document, numbers, self.window_id, cx);
        let mut new_tab =
            Tab::new(tab.document, untitled, tab.loading, tab.encoding_chosen, tab.previewing, window, cx);
        new_tab.pinned = tab.pinned;
        // Counted before the tab joins them.
        let pinned = self.pinned_count();
        let mut index = self.tabs.push(new_tab);
        if tab.pinned {
            self.tabs.move_tab(index, pinned);
            index = pinned;
        }
        self.settle(index, tab.selection, tab.notice, window, cx);
        self.send_to(index, tab.place, cx);
        // Without a selection to come back to, a tab that follows its file goes to its end.
        if tab.following {
            self.start_following(index, tab.selection.is_none(), window, cx);
        }
        self.activate(index, window, cx);
    }

    /// Puts a new tab in order: the selection it comes with, at once or once its file has loaded,
    /// what it tells over its text, and a warning of bytes lost in reading.
    fn settle(
        &mut self,
        index: usize,
        selection: Option<Selection>,
        notice: Option<Notice>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(notice) = notice {
            self.notify_tab(index, notice, cx);
        }
        if let Some(selection) = selection
            && let Some(tab) = self.tabs.get_mut(index)
        {
            if tab.document.read(cx).is_preview() {
                tab.pending_selection = Some(Pending::new(selection, &tab.editor, cx));
            } else {
                tab.editor.update(cx, |editor, cx| editor.select(selection, window, cx));
            }
        }
        self.check_losses(index, cx);
    }

    /// Sends the caret of the tab at `index` to `place`, a line and a column from zero, once its
    /// file has loaded: Go to Line asked so in the window the tab comes from.
    fn send_to(&mut self, index: usize, place: Option<(usize, usize)>, cx: &mut Context<Self>) {
        let (Some(place), Some(tab)) = (place, self.tabs.get_mut(index)) else { return };
        if tab.document.read(cx).is_preview() {
            tab.pending_selection = None;
            tab.pending_place = Some(Pending::new(place, &tab.editor, cx));
        }
    }

    /// Whether the document of the active tab can be printed: it is there, and not still loading.
    pub fn can_print(&self, cx: &App) -> bool {
        !self.document().read(cx).is_preview()
    }

    /// File ▸ Print: the document of the active tab — its text, or its page as the preview shows
    /// it — is laid out for paper in the background and printed as the system prints. A document
    /// larger than a large file is not printed; a second Print waits for the first.
    pub fn print(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.printing.is_some() {
            return;
        }
        let index = self.tabs.active_index();
        let previewing = self.previewing(cx);
        let pages = {
            let Some(tab) = self.tabs.get(index) else { return };
            let doc = tab.document.read(cx);
            if doc.is_preview() {
                return;
            }
            if doc.is_large() {
                None
            } else {
                // The pages are of the document as it is now, changes and all; the Markdown as it
                // shows.
                let text = doc.text();
                let text = String::from_utf8_lossy(&text.to_vec(0..text.len())).into_owned();
                let source = if previewing {
                    let folder = doc.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
                    Source::Markdown { text, folder, diagram_error: tr(Key::MarkdownDiagramError).to_owned() }
                } else {
                    Source::Text(text)
                };
                let title = doc
                    .path
                    .as_deref()
                    .and_then(Path::file_name)
                    .map_or_else(|| tr(Key::FileUntitled).to_owned(), |name| name.to_string_lossy().into_owned());
                Some((source, title, tab.document.entity_id()))
            }
        };
        let Some((source, title, document)) = pages else {
            self.notify_tab(index, notices::print_too_large(), cx);
            return;
        };
        let settings = EditorSettings::current(cx);
        let style = PrintStyle::new(settings.font.as_deref(), settings.font_size, settings.tab_width);
        let cancel = migpad_ui::print::Cancel::new();
        self.notify_tab(index, notices::print_preparing(), cx);
        let task = crate::print::run(source, style, title, cancel.clone(), document, window, cx);
        self.printing = Some(crate::print::PrintJob { cancel, _task: task });
        cx.notify();
    }

    /// The printing of the window is over, whatever it told: another Print can start.
    pub(crate) fn print_finished(&mut self, cx: &mut Context<Self>) {
        self.printing = None;
        cx.notify();
    }

    /// Shows a notification over the text of the active tab.
    pub fn notify(&mut self, notice: Notice, cx: &mut Context<Self>) {
        let index = self.tabs.active_index();
        self.notify_tab(index, notice, cx);
    }

    /// Shows a notification over the text of the tab at `index`, in place of one about the same.
    fn notify_tab(&mut self, index: usize, notice: Notice, cx: &mut Context<Self>) {
        let id = self.next_notice;
        self.next_notice += 1;
        if let Some(tab) = self.tabs.get_mut(index) {
            if let Some(topic) = notice.topic {
                tab.notices.retain(|(_, old)| old.topic != Some(topic));
            }
            tab.notices.push((id, notice));
            cx.notify();
        }
    }

    /// Closes the notifications about `topic` of every tab: what they told is over.
    pub fn clear_topic(&mut self, topic: Topic, cx: &mut Context<Self>) {
        for index in 0..self.tabs.len() {
            self.clear_notices(index, topic, cx);
        }
    }

    /// Closes the notifications about `topic` of the tab at `index`: what they told is over.
    fn clear_notices(&mut self, index: usize, topic: Topic, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.notices.retain(|(_, notice)| notice.topic != Some(topic));
            cx.notify();
        }
    }

    /// A button of the notification `id` of the tab with `document`: what the button says is done,
    /// and the notification closes — but for showing the first place, after which the rest of its
    /// buttons are still to choose from.
    fn run_notice_action(
        &mut self,
        document: EntityId,
        id: u64,
        action: NoticeAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_of(document) else { return };
        // A save that failed — Save As… and Save with Encoding too — is done again to the file it
        // aimed at, in the format it aimed at.
        let target = self.tabs.get(index).and_then(|tab| {
            tab.notices.iter().find(|(notice, _)| *notice == id).and_then(|(_, notice)| notice.target.clone())
        });
        let format = target.as_ref().map(|target| target.format);
        let target = target.map(|target| target.path);
        if !matches!(action, NoticeAction::ShowFirst(_)) {
            self.close_notice(document, id, cx);
        }
        match action {
            NoticeAction::SaveInUtf8 => {
                let format = format.or_else(|| self.tabs.get(index).map(|tab| tab.document.read(cx).format));
                let format = format.map(|format| Format { encoding: Encoding::UTF_8, bom: false, ..format });
                self.save_into(index, target, format, false, window, cx).detach();
            }
            NoticeAction::ShowFirst(pos) => {
                self.activate(index, window, cx);
                // The character itself is selected: it shows better than a caret beside it.
                let text = self.document().read(cx).text();
                let pos = pos.min(text.len());
                let selection = Selection { anchor: pos, head: text.next_char_boundary(pos, text.len()) };
                self.editor().update(cx, |editor, cx| editor.select(selection, window, cx));
            }
            NoticeAction::SaveReplacing => {
                // What would be lost is replaced in the text first, as the file gets it: the window
                // shows what is saved, and undo brings the characters back.
                let Some(tab) = self.tabs.get(index) else { return };
                let (document, editor) = (tab.document.clone(), tab.editor.clone());
                let selection = editor.read(cx).selection();
                let format = format.unwrap_or(document.read(cx).format);
                let replaced = document.update(cx, |doc, cx| {
                    let result = doc.replace_losses(format.encoding, selection, Instant::now());
                    cx.notify();
                    result
                });
                let Ok(after) = replaced else { return };
                editor.update(cx, |editor, cx| editor.select(after, window, cx));
                self.save_into(index, target, Some(format), true, window, cx).detach();
            }
            NoticeAction::SaveAs => self.save_as(index, format, window, cx).detach(),
            NoticeAction::LoadFromDisk => self.read_again(index, None, window, cx),
            NoticeAction::KeepMine => self.keep_mine(index, cx),
            NoticeAction::OpenSettings => cx.defer(settings::open_file),
            NoticeAction::CancelPrint => {
                // What lays the pages out stops: nothing is printed, and the notice of it is gone.
                if let Some(printing) = self.printing.take() {
                    printing.cancel.stop();
                }
                self.clear_notices(index, Topic::Print, cx);
            }
        }
    }

    /// Opens files chosen in the dialog of the system into tabs.
    pub fn open_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(open_options());
        cx.spawn_in(window, async move |workspace, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await {
                let _ = workspace.update_in(cx, |workspace, window, cx| workspace.open_paths(&paths, window, cx));
            }
        })
        .detach();
    }

    /// Saves the document of the active tab: to its file, or to one chosen if it has none.
    pub fn save_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.tabs.active_index();
        self.save(index, None, false, window, cx).detach();
    }

    pub fn save_as_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.tabs.active_index();
        self.save_as(index, None, window, cx).detach();
    }

    /// File ▸ Save with Encoding: the document of the active tab goes to its file in `encoding`,
    /// with a byte order mark or without — whether or not it has changes; an untitled one goes to a
    /// file chosen in the dialog of the system.
    pub fn save_with_encoding(&mut self, encoding: Encoding, bom: bool, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.tabs.active_index();
        let doc = self.document().read(cx);
        // Not over a file followed: that would drop what is added to it meanwhile.
        if doc.is_preview() || doc.is_read_only() {
            return;
        }
        let format = Format { encoding, bom, ..doc.format };
        self.save(index, Some(format), false, window, cx).detach();
    }

    /// File ▸ Reopen with Encoding: the file of the active tab is read again in `encoding`, the
    /// caret where it was. Changes of the document are not lost: its text goes among the closed
    /// tabs, which the tab tells.
    pub fn reopen_with_encoding(&mut self, encoding: Encoding, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.tabs.active_index();
        self.read_again(index, Some(encoding), window, cx);
    }

    /// Edit ▸ Line Endings: every line break of the document of the active tab becomes `to`, as
    /// one undo step, and Enter inserts it from now on. Not in a large file.
    pub fn convert_line_endings(&mut self, to: LineEnding, window: &mut Window, cx: &mut Context<Self>) {
        let (document, editor) = (self.document().clone(), self.editor().clone());
        if document.read(cx).is_large() {
            let title = Self::tab_title(self.tabs.active(), cx);
            return self.notify(notices::too_large_to_convert(&title), cx);
        }
        let selection = editor.read(cx).selection();
        let converted = document.update(cx, |doc, cx| {
            let converted = doc.convert_line_endings(to, selection, Instant::now());
            cx.notify();
            converted
        });
        if let Ok(Some(after)) = converted {
            editor.update(cx, |editor, cx| editor.select(after, window, cx));
        }
        refresh_menus(cx);
    }

    /// Saves the document of the tab at `index` to its file in `format`, or in its own format; an
    /// untitled one goes to a file chosen in the dialog of the system. With `accept_losses`
    /// characters that cannot be written are replaced; without, the file is not written and a
    /// notification tells why ([ADR 0015]). Returns whether the document is saved: written, or
    /// with nothing to write — once the dialog is answered, for an untitled one.
    pub fn save(
        &mut self,
        index: usize,
        format: Option<Format>,
        accept_losses: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        let Some(tab) = self.tabs.get(index) else { return Task::ready(false) };
        let doc = tab.document.read(cx);
        let Some(path) = doc.path.clone() else { return self.save_as(index, format, window, cx) };
        // Nothing to write: the text is as it was read or saved. The file may have changed since —
        // another program writes it, as a log followed — which writing would undo: it is read
        // again instead, as when the window comes back. A file gone is written anew, but not one
        // followed.
        if format.is_none() && !doc.is_modified() && doc.disk.is_some() {
            let now = Fingerprint::of_path(&path);
            let followed = doc.is_read_only();
            if followed || now.is_ok() {
                if !followed && now.ok() != doc.disk {
                    self.check_files(cx);
                }
                return Task::ready(true);
            }
        }
        Task::ready(self.save_to(index, path, format, accept_losses, cx))
    }

    /// Saves the document of the tab at `index` to `target`, the file a failed save aimed at, or as
    /// [`Workspace::save`] does without one.
    fn save_into(
        &mut self,
        index: usize,
        target: Option<PathBuf>,
        format: Option<Format>,
        accept_losses: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        match target {
            Some(path) => Task::ready(self.save_to(index, path, format, accept_losses, cx)),
            None => self.save(index, format, accept_losses, window, cx),
        }
    }

    /// Saves the document of the tab at `index` to `path`.
    fn save_to(
        &mut self,
        index: usize,
        path: PathBuf,
        format: Option<Format>,
        accept_losses: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(document) = self.tabs.get(index).map(|tab| tab.document.clone()) else { return false };
        let previous = document.read(cx).format.encoding;
        let format = format.unwrap_or(document.read(cx).format);
        let result = document.update(cx, |doc, cx| {
            let result = doc.save(&path, format, accept_losses);
            if result.is_ok() {
                cx.notify();
            }
            result
        });
        match result {
            Ok(()) => {
                // The check marks of the encodings follow the format saved.
                refresh_menus(cx);
                // An untitled document has a name now: its number is free for a new one; a file that
                // was gone is there again.
                if let Some(tab) = self.tabs.get_mut(index) {
                    tab.untitled = None;
                    tab.missing = false;
                    // Saved in another encoding: a choice, which reading the file again keeps.
                    tab.encoding_chosen |= format.encoding != previous;
                }
                self.clear_notices(index, Topic::Save, cx);
                self.clear_notices(index, Topic::Disk, cx);
                cx.add_recent_document(&path);
                if let Some(tab) = self.tabs.get(index) {
                    let selection = tab.editor.read(cx).selection();
                    recent::saved(&path, format.encoding, selection, cx);
                }
                // The settings edited in MigPad take effect once saved.
                if settings::is_settings_file(&path, cx) {
                    cx.defer(settings::check_file);
                }
                true
            }
            Err(error) => {
                let notice = notices::save_failed(document.read(cx), &path, format, &error);
                if let Some(notice) = notice {
                    self.notify_tab(index, notice, cx);
                }
                false
            }
        }
    }

    /// Saves the document of the tab at `index` to a file chosen in the dialog of the system,
    /// next to its own file or in the home folder, under its name, in `format` or its own; tells
    /// whether it was saved.
    pub fn save_as(
        &mut self,
        index: usize,
        format: Option<Format>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        let Some(tab) = self.tabs.get(index) else { return Task::ready(false) };
        // A file followed is not written, and the tab would follow the copy.
        if tab.document.read(cx).is_read_only() {
            return Task::ready(false);
        }
        let document = tab.document.entity_id();
        let (folder, name) = match &tab.document.read(cx).path {
            Some(path) => {
                (path.parent().map(Path::to_path_buf), path.file_name().map(|name| name.to_string_lossy().into_owned()))
            }
            None => (None, Some(format!("{}.txt", Self::tab_title(tab, cx)))),
        };
        let folder = folder.or_else(std::env::home_dir).unwrap_or_default();
        let chosen = cx.prompt_for_new_path(&folder, name.as_deref());
        cx.spawn_in(window, async move |workspace, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return false };
            workspace
                .update(cx, |workspace, cx| {
                    workspace.tab_of(document).is_some_and(|index| workspace.save_to(index, path, format, false, cx))
                })
                .unwrap_or(false)
        })
    }

    /// Shows a notification over the text of the tab with `document`.
    pub(crate) fn notify_document(&mut self, document: EntityId, notice: Notice, cx: &mut Context<Self>) {
        if let Some(index) = self.tab_of(document) {
            self.notify_tab(index, notice, cx);
        }
    }

    fn tab_of(&self, document: EntityId) -> Option<usize> {
        self.tabs.position(|tab| tab.document.entity_id() == document)
    }

    /// Closes the notification `id` of the tab with `document`.
    fn close_notice(&mut self, document: EntityId, id: u64, cx: &mut Context<Self>) {
        if let Some(index) = self.tab_of(document)
            && let Some(tab) = self.tabs.get_mut(index)
        {
            tab.notices.retain(|(notice, _)| *notice != id);
            cx.notify();
        }
    }

    /// Tells of bytes that could not be read in the encoding of the file of a tab, once it is loaded.
    fn check_losses(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else { return };
        let doc = tab.document.read(cx);
        if tab.losses_checked || doc.is_preview() {
            return;
        }
        let notice = notices::decode_losses(doc);
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.losses_checked = true;
        }
        if let Some(notice) = notice {
            self.notify_tab(index, notice, cx);
        }
    }

    /// A new tab with an untitled document.
    pub fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let document = journals::document(Document::new(), cx);
        self.add_tab(ForTab::new(document, None, None), window, cx);
    }

    /// Opens files into tabs: a file open in a window already comes forward there.
    pub fn open_paths(&mut self, paths: &[impl AsRef<Path>], window: &mut Window, cx: &mut Context<Self>) {
        for path in paths {
            let path = path.as_ref();
            if let Some(index) = self.find(path, cx) {
                self.activate(index, window, cx);
                continue;
            }
            if let Some((other, index)) = windows::find_open(path, cx) {
                let _ = other.update(cx, |workspace, window, cx| {
                    workspace.activate(index, window, cx);
                    window.activate_window();
                });
                continue;
            }
            match windows::open_file(path, cx) {
                Opening::Document(document, loading) => self.add_tab(ForTab::new(document, loading, None), window, cx),
                Opening::Failed(notice) => self.notify(notice, cx),
            }
        }
    }

    /// Switches to the tab at `index`: its view takes the focus, the bar scrolls to show it.
    pub fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.activate(index) {
            return;
        }
        self.reveal_tab = true;
        // Go to Line asks a line of the text, which a page hides; the find bar goes through what
        // shows — the page too.
        if self.previewing(cx) {
            if let Some(bar) = self.find_bar_shown() {
                bar.update(cx, |bar, cx| bar.stop_replacing(cx));
            }
            self.hide_go_to_bar(cx);
        }
        self.focus_content(window, cx);
        self.update_title(window, cx);
        refresh_menus(cx);
        cx.notify();
    }

    pub fn activate_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs.activate_next();
        self.activate(self.tabs.active_index(), window, cx);
    }

    pub fn activate_previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs.activate_previous();
        self.activate(self.tabs.active_index(), window, cx);
    }

    /// Switches to the tab at `index` from the left, or to the last one if there are fewer tabs, as
    /// Cmd+1…8 do; `None` is the last tab, as Cmd+9.
    pub fn select(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let last = self.tabs.len() - 1;
        self.activate(index.map_or(last, |index| index.min(last)), window, cx);
    }

    /// The number of pinned tabs at the start of the tab bar.
    fn pinned_count(&self) -> usize {
        self.tabs.iter().take_while(|tab| tab.pinned).count()
    }

    /// Pins the tab at `index`: it goes after the pinned tabs there are already.
    pub fn pin_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        let pinned = self.pinned_count();
        let Some(tab) = self.tabs.get_mut(index) else { return };
        if tab.pinned {
            return;
        }
        tab.pinned = true;
        self.tabs.move_tab(index, pinned);
        cx.notify();
    }

    /// Unpins the tab at `index`: it goes first among the tabs not pinned.
    pub fn unpin_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        let pinned = self.pinned_count();
        let Some(tab) = self.tabs.get_mut(index) else { return };
        if !tab.pinned {
            return;
        }
        tab.pinned = false;
        self.tabs.move_tab(index, pinned.saturating_sub(1));
        cx.notify();
    }

    /// Moves a tab dragged from `from` to `to`, respecting the boundary between pinned and
    /// unpinned tabs: a pinned tab stays among pinned, an unpinned among unpinned.
    pub fn move_tab(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let pinned = self.pinned_count();
        let from_pinned = from < pinned;
        let to = if from_pinned { to.min(pinned.saturating_sub(1)) } else { to.max(pinned) };
        self.tabs.move_tab(from, to);
        cx.notify();
    }

    /// Closes the tab at `index`; if its document has changes, asks first whether to save them
    /// ([ADR 0020]): the tab stays if the question is cancelled or the document is not saved. The
    /// last tab closes the window.
    pub fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else { return };
        if tab.pinned {
            return;
        }
        if !tab.has_changes(cx) {
            return self.close_tab_now(index, window, cx);
        }
        if self.asking {
            return;
        }
        let (document, title) = (tab.document.entity_id(), Self::tab_title(tab, cx));
        // The tab asked about is the one shown.
        self.activate(index, window, cx);
        let question = fill(Key::CloseQuestion, &[("file", &title)]);
        let answer = self.ask_to_save(&question, tr(Key::CloseDetail), tr(Key::CloseSave), window, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            let close = match answer.await {
                SaveAnswer::Save => {
                    let save =
                        workspace.update_in(cx, |workspace, window, cx| workspace.save_document(document, window, cx));
                    let Ok(save) = save else { return };
                    save.await
                }
                SaveAnswer::DontSave => workspace.update(cx, |workspace, _| workspace.discard(document)).is_ok(),
                SaveAnswer::Cancel => false,
            };
            if close {
                let _ = workspace.update_in(cx, |workspace, window, cx| {
                    if let Some(index) = workspace.tab_of(document) {
                        workspace.close_tab_now(index, window, cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Asks over the window whether to save the changes before closing: `question`, `detail`, and
    /// the buttons `save`, Don't Save and Cancel. Escape cancels; the answer is Cancel too if the
    /// question goes away unanswered.
    fn ask_to_save(
        &mut self,
        question: &str,
        detail: &str,
        save: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<SaveAnswer> {
        let buttons = [
            PromptButton::new(save),
            PromptButton::new(tr(Key::CloseDontSave)),
            PromptButton::cancel(tr(Key::CloseCancel)),
        ];
        self.asking = true;
        let answer = window.prompt(PromptLevel::Warning, question, Some(detail), &buttons, cx);
        cx.spawn(async move |workspace, cx| {
            let answer = answer.await;
            let _ = workspace.update(cx, |workspace, _| workspace.asking = false);
            match answer {
                Ok(0) => SaveAnswer::Save,
                Ok(1) => SaveAnswer::DontSave,
                _ => SaveAnswer::Cancel,
            }
        })
    }

    /// Closes the tab at `index` as it is: its changes, if any, were saved or are to be dropped. The
    /// last tab closes the window.
    fn close_tab_now(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() == 1 {
            self.remember_tabs(cx);
            window.remove_window();
            return;
        }
        let was_active = index == self.tabs.active_index();
        let Some(tab) = self.tabs.remove(index) else { return };
        windows::remember_tab(tab.close(cx), cx);
        if was_active {
            let active = self.tabs.active_index();
            self.activate(active, window, cx);
        } else {
            cx.notify();
        }
    }

    /// Saves the document `document`: to its file, or to one chosen if it has none. Tells whether
    /// it was saved, once the dialog of an untitled one is answered.
    fn save_document(&mut self, document: EntityId, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        match self.tab_of(document) {
            Some(index) => self.save(index, None, false, window, cx),
            None => Task::ready(false),
        }
    }

    /// Drops the changes of the document `document` as its tab closes: they were not to be saved.
    fn discard(&mut self, document: EntityId) {
        if let Some(index) = self.tab_of(document)
            && let Some(tab) = self.tabs.get_mut(index)
        {
            tab.discarded = true;
        }
    }

    /// Whether a document of the window has changes to save.
    pub fn has_changes(&self, cx: &App) -> bool {
        self.tabs.iter().any(|tab| tab.has_changes(cx))
    }

    /// The documents of the window with changes to save, and their names.
    pub fn changed_documents(&self, cx: &App) -> Vec<(Entity<Document>, String)> {
        self.tabs
            .iter()
            .filter(|tab| tab.has_changes(cx))
            .map(|tab| (tab.document.clone(), Self::tab_title(tab, cx)))
            .collect()
    }

    /// Asks before quitting whether to save the documents `unkept` — of this window and others —
    /// whose changes no journal keeps: they would be lost. Save saves each in turn, its tab shown,
    /// and quits once all are saved; Don't Save quits.
    pub fn ask_before_quitting(
        &mut self,
        unkept: Vec<(WindowHandle<Workspace>, EntityId, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.asking {
            return;
        }
        let files: Vec<String> = unkept.iter().map(|(_, _, name)| fill(Key::CloseFile, &[("file", name)])).collect();
        let detail = fill(Key::CloseQuitDetail, &[("files", &files.join(", "))]);
        let answer = self.ask_to_save(tr(Key::CloseQuitQuestion), &detail, tr(Key::CloseSaveAll), window, cx);
        cx.spawn(async move |_, cx| {
            match answer.await {
                SaveAnswer::Save => {
                    for (window, document, _) in unkept {
                        let save = window.update(cx, |workspace, window, cx| {
                            if let Some(index) = workspace.tab_of(document) {
                                workspace.activate(index, window, cx);
                                window.activate_window();
                            }
                            workspace.save_document(document, window, cx)
                        });
                        let Ok(save) = save else { return };
                        if !save.await {
                            return;
                        }
                    }
                }
                SaveAnswer::DontSave => {}
                SaveAnswer::Cancel => return,
            }
            cx.update(session::quit_now);
        })
        .detach();
    }

    /// Alt or F10: brings the keyboard to the menu bar, or back. Not when the window is not active:
    /// Alt released after switching windows with Alt+Tab is not for the menus.
    pub fn toggle_menu_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu_bar) = &self.menu_bar
            && window.is_window_active()
        {
            menu_bar.update(cx, |menu_bar, cx| menu_bar.toggle(window, cx));
        }
    }

    /// Closes the window; its tabs go among the closed ones. Changes to save are asked about
    /// first, in one question for all the documents that have them ([ADR 0020]) — but those of
    /// pinned tabs that a journal keeps: pinned tabs open again at the next start, with their
    /// changes.
    pub fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The last window: closing it is quitting, which keeps the window for the next start, as
        // its button does — once this window is done with the action. The settings window does
        // not count: it closes with the program.
        if windows::document_windows(cx) == 1 {
            cx.defer(session::quit);
            return;
        }
        let pinned: Vec<Entity<Document>> =
            self.tabs.iter().filter(|tab| tab.pinned).map(|tab| tab.document.clone()).collect();
        let kept: Vec<EntityId> = pinned
            .into_iter()
            .filter(|document| document.update(cx, |doc, _| doc.keep_changes()))
            .map(|document| document.entity_id())
            .collect();
        let changed: Vec<(EntityId, String)> = self
            .tabs
            .iter()
            .filter(|tab| tab.has_changes(cx) && !kept.contains(&tab.document.entity_id()))
            .map(|tab| (tab.document.entity_id(), Self::tab_title(tab, cx)))
            .collect();
        if changed.is_empty() {
            self.remember_tabs(cx);
            window.remove_window();
            return;
        }
        if self.asking {
            return;
        }
        let (question, detail, save) = match changed.as_slice() {
            [(document, title)] => {
                if let Some(index) = self.tab_of(*document) {
                    self.activate(index, window, cx);
                }
                let question = fill(Key::CloseQuestion, &[("file", title)]);
                (question, tr(Key::CloseDetail).to_owned(), tr(Key::CloseSave))
            }
            _ => {
                let files: Vec<String> =
                    changed.iter().map(|(_, title)| fill(Key::CloseFile, &[("file", title)])).collect();
                let detail = fill(Key::CloseWindowDetail, &[("files", &files.join(", "))]);
                (tr(Key::CloseWindowQuestion).to_owned(), detail, tr(Key::CloseSaveAll))
            }
        };
        let answer = self.ask_to_save(&question, &detail, save, window, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            match answer.await {
                SaveAnswer::Save => {
                    // Each in turn, its tab shown: the dialog of an untitled one and what went
                    // wrong are about the document in view. One not saved keeps the window open.
                    for (document, _) in changed {
                        let save = workspace.update_in(cx, |workspace, window, cx| {
                            if let Some(index) = workspace.tab_of(document) {
                                workspace.activate(index, window, cx);
                            }
                            workspace.save_document(document, window, cx)
                        });
                        let Ok(save) = save else { return };
                        if !save.await {
                            return;
                        }
                    }
                }
                SaveAnswer::DontSave => {
                    let _ = workspace.update(cx, |workspace, _| {
                        for (document, _) in &changed {
                            workspace.discard(*document);
                        }
                    });
                }
                SaveAnswer::Cancel => return,
            }
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                workspace.remember_tabs(cx);
                window.remove_window();
            });
        })
        .detach();
    }

    /// The window closes: it is kept among the closed ones, with its tabs, and comes back whole.
    pub fn remember_tabs(&mut self, cx: &mut App) {
        let tabs = self.tabs.iter().map(|tab| tab.close(cx)).collect();
        windows::remember_window(tabs, self.tabs.active_index(), cx);
    }

    /// Closes all tabs except the one at `keep`, asking about changes to save; pinned tabs stay.
    pub fn close_others(&mut self, keep: usize, window: &mut Window, cx: &mut Context<Self>) {
        if keep >= self.tabs.len() {
            return;
        }
        let keep_id = self.tabs.get(keep).map(|tab| tab.document.entity_id());
        let to_close: Vec<EntityId> = self
            .tabs
            .iter()
            .filter(|tab| !tab.pinned)
            .map(|tab| tab.document.entity_id())
            .filter(|id| Some(*id) != keep_id)
            .collect();
        self.close_batch(to_close, window, cx);
    }

    /// Closes all tabs to the right of the one at `after`, asking about changes to save; pinned
    /// tabs stay.
    pub fn close_to_right(&mut self, after: usize, window: &mut Window, cx: &mut Context<Self>) {
        if after >= self.tabs.len() {
            return;
        }
        let to_close: Vec<EntityId> =
            self.tabs.iter().skip(after + 1).filter(|tab| !tab.pinned).map(|tab| tab.document.entity_id()).collect();
        self.close_batch(to_close, window, cx);
    }

    /// Closes the tabs whose documents are in `to_close`, asking about changes to save.
    fn close_batch(&mut self, to_close: Vec<EntityId>, window: &mut Window, cx: &mut Context<Self>) {
        if to_close.is_empty() {
            return;
        }
        let mut changed: Vec<(EntityId, String)> = Vec::new();
        for &id in &to_close {
            if let Some(i) = self.tab_of(id)
                && let Some(tab) = self.tabs.get(i)
                && tab.has_changes(cx)
            {
                changed.push((id, Self::tab_title(tab, cx)));
            }
        }
        for &id in to_close.iter().rev() {
            if let Some(i) = self.tab_of(id)
                && !self.tabs.get(i).is_some_and(|tab| tab.has_changes(cx))
            {
                self.close_tab_now(i, window, cx);
            }
        }
        if changed.is_empty() {
            return;
        }
        if self.asking {
            return;
        }
        let (question, detail, save) = match changed.as_slice() {
            [(id, title)] => {
                if let Some(index) = self.tab_of(*id) {
                    self.activate(index, window, cx);
                }
                let question = fill(Key::CloseQuestion, &[("file", title)]);
                (question, tr(Key::CloseDetail).to_owned(), tr(Key::CloseSave))
            }
            _ => {
                let files: Vec<String> =
                    changed.iter().map(|(_, title)| fill(Key::CloseFile, &[("file", title)])).collect();
                let detail = fill(Key::CloseWindowDetail, &[("files", &files.join(", "))]);
                (tr(Key::CloseWindowQuestion).to_owned(), detail, tr(Key::CloseSaveAll))
            }
        };
        let answer = self.ask_to_save(&question, &detail, save, window, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            match answer.await {
                SaveAnswer::Save => {
                    for (document, _) in &changed {
                        let save = workspace.update_in(cx, |workspace, window, cx| {
                            if let Some(index) = workspace.tab_of(*document) {
                                workspace.activate(index, window, cx);
                            }
                            workspace.save_document(*document, window, cx)
                        });
                        let Ok(save) = save else { return };
                        if !save.await {
                            return;
                        }
                    }
                }
                SaveAnswer::DontSave => {
                    let _ = workspace.update(cx, |workspace, _| {
                        for (document, _) in &changed {
                            workspace.discard(*document);
                        }
                    });
                }
                SaveAnswer::Cancel => return,
            }
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                for (document, _) in &changed {
                    if let Some(index) = workspace.tab_of(*document) {
                        workspace.close_tab_now(index, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Copies the path of the file at tab `index` to the clipboard.
    pub fn copy_tab_path(&self, index: usize, cx: &mut App) {
        if let Some(tab) = self.tabs.get(index)
            && let Some(path) = &tab.document.read(cx).path
        {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(path.display().to_string()));
        }
    }

    /// Opens the folder of the file at tab `index` in the file manager.
    pub fn reveal_tab_file(&self, index: usize, cx: &App) {
        if let Some(tab) = self.tabs.get(index)
            && let Some(path) = &tab.document.read(cx).path
        {
            reveal_in_file_manager(path);
        }
    }

    /// Opens the context menu of the tab at `index` by a right click at `position`.
    pub fn open_tab_context_menu(
        &mut self,
        index: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(index) else { return };
        let has_path = tab.document.read(cx).path.is_some();
        let is_pinned = tab.pinned;
        let has_others = self.tabs.iter().any(|t| !t.pinned && t.document.entity_id() != tab.document.entity_id());
        let has_right = self.tabs.iter().skip(index + 1).any(|t| !t.pinned);
        let reveal_key = if cfg!(target_os = "macos") {
            Key::FileRevealMacos
        } else if cfg!(target_os = "windows") {
            Key::FileRevealWindows
        } else {
            Key::FileRevealLinux
        };
        let pin_item = if is_pinned {
            ItemSpec::Action {
                label: tr(Key::FileUnpinTab).into(),
                mnemonic: mnemonic(Key::FileUnpinTab),
                keys: None,
                checked: None,
                enabled: true,
                action: Box::new(UnpinTabAt(index)),
            }
        } else {
            ItemSpec::Action {
                label: tr(Key::FilePinTab).into(),
                mnemonic: mnemonic(Key::FilePinTab),
                keys: None,
                checked: None,
                enabled: true,
                action: Box::new(PinTabAt(index)),
            }
        };
        let follow_item = ItemSpec::Action {
            label: tr(Key::ViewFollowFile).into(),
            mnemonic: mnemonic(Key::ViewFollowFile),
            keys: None,
            checked: Some(tab.following),
            enabled: self.can_follow(index, cx),
            action: Box::new(FollowTabAt(index)),
        };
        let items = vec![
            pin_item,
            follow_item,
            ItemSpec::Separator,
            ItemSpec::Action {
                label: tr(Key::FileCloseTab).into(),
                mnemonic: mnemonic(Key::FileCloseTab),
                keys: None,
                checked: None,
                enabled: !is_pinned,
                action: Box::new(CloseTabAt(index)),
            },
            ItemSpec::Action {
                label: tr(Key::FileCloseOtherTabs).into(),
                mnemonic: mnemonic(Key::FileCloseOtherTabs),
                keys: None,
                checked: None,
                enabled: has_others,
                action: Box::new(CloseOtherTabs(index)),
            },
            ItemSpec::Action {
                label: tr(Key::FileCloseTabsToRight).into(),
                mnemonic: mnemonic(Key::FileCloseTabsToRight),
                keys: None,
                checked: None,
                enabled: has_right,
                action: Box::new(CloseTabsToRight(index)),
            },
            ItemSpec::Separator,
            ItemSpec::Action {
                label: tr(Key::FileCopyPath).into(),
                mnemonic: mnemonic(Key::FileCopyPath),
                keys: None,
                checked: None,
                enabled: has_path,
                action: Box::new(CopyTabPath(index)),
            },
            ItemSpec::Action {
                label: tr(reveal_key).into(),
                mnemonic: mnemonic(reveal_key),
                keys: None,
                checked: None,
                enabled: has_path,
                action: Box::new(RevealTabFile(index)),
            },
        ];
        self.show_menu(items, position, false, None, window, cx);
    }

    /// Receives a tab dragged from another window, inserting it at `position`.
    pub fn receive_tab(&mut self, dragged: &DraggedTab, position: usize, window: &mut Window, cx: &mut Context<Self>) {
        let source_window = dragged.source_window();
        let document_id = dragged.document_id();
        let source =
            cx.windows().into_iter().filter_map(|w| w.downcast::<Workspace>()).find(|w| w.window_id() == source_window);
        let Some(source) = source else { return };
        let extracted =
            source.update(cx, |workspace, window, cx| workspace.extract_tab_by_document(document_id, window, cx));
        let Ok(Some(extracted)) = extracted else { return };
        self.add_tab(extracted, window, cx);
        // The tab added is the active one, at the end or after the pinned tabs: it goes where it
        // was dropped, on its side of the pinned ones.
        let added = self.tabs.active_index();
        self.move_tab(added, position, cx);
    }

    /// Takes a tab out of the window without remembering it as closed: it is being transferred to
    /// another window. The last tab closes the window.
    fn extract_tab_by_document(
        &mut self,
        document: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ForTab> {
        let index = self.tab_of(document)?;
        let tab = self.tabs.get(index)?;
        let doc = tab.document.clone();
        let encoding_chosen = tab.encoding_chosen;
        let (pinned, previewing, following) = (tab.pinned, Some(tab.previewing), tab.following);
        // A tab that follows its file with the caret at the end goes on at the end, once loaded.
        let selection = (!(following && tab.at_end(cx))).then(|| tab.kept_selection(cx));
        // Still loading, it shows how far, tells if the rest does not come, and goes where it was
        // sent to once loaded.
        let loading = tab.loading.clone();
        let place = tab.pending_place.and_then(|pending| pending.still(&tab.editor, cx));
        if self.tabs.len() == 1 {
            window.remove_window();
            return Some(ForTab {
                document: doc,
                loading,
                selection,
                notice: None,
                encoding_chosen,
                pinned,
                previewing,
                following,
                place,
            });
        }
        let was_active = index == self.tabs.active_index();
        self.tabs.remove(index);
        if was_active {
            let active = self.tabs.active_index();
            self.activate(active, window, cx);
        } else {
            cx.notify();
        }
        Some(ForTab {
            document: doc,
            loading,
            selection,
            notice: None,
            encoding_chosen,
            pinned,
            previewing,
            following,
            place,
        })
    }

    /// A tab dropped on the window outside the tab bar: if from this window, tear it off into a new
    /// window; if from another, add it here.
    fn tab_dropped_outside_bar(&mut self, dragged: &DraggedTab, window: &mut Window, cx: &mut Context<Self>) {
        if dragged.source_window() == self.window_id {
            if self.tabs.len() == 1 {
                return;
            }
            if let Some(tab) = self.extract_tab_by_document(dragged.document_id(), window, cx) {
                cx.defer(move |cx| {
                    windows::open_window_with(vec![tab], Vec::new(), None, cx);
                });
            }
        } else {
            self.receive_tab(dragged, self.tabs.len(), window, cx);
        }
    }

    /// Where a tab dropped at `point` of the window goes among its tabs: between them over the bar,
    /// after the last one elsewhere.
    pub fn drop_index(&self, point: Point<Pixels>) -> usize {
        let offset = self.tab_scroll.offset();
        let tabs: Vec<_> = (0..self.tabs.len())
            .map_while(|index| self.tab_scroll.bounds_for_item(index))
            .map(|tab| Bounds::new(tab.origin + offset, tab.size))
            .collect();
        migpad_ui::drop_position(&tabs, point).unwrap_or(self.tabs.len())
    }

    /// Whether the window can take a tab from another: not while it asks a question, which the
    /// tab would take the keyboard from, and which would close the window with the tab.
    pub fn takes_tabs(&self, window: &Window) -> bool {
        !self.asking && !window.has_active_prompt()
    }

    /// A tab of this window dragged on: outside of it, the window under the pointer shows where the
    /// tab would go, and on macOS the tab follows the pointer where letting it go does something —
    /// GPUI draws it only in its window.
    fn tab_dragged(&mut self, event: &DragMoveEvent<DraggedTab>, window: &mut Window, cx: &mut Context<Self>) {
        let dragged = event.drag(cx).clone();
        if dragged.source_window() != self.window_id {
            return;
        }
        // The button went up where the window did not see it: the drag is over.
        if event.event.pressed_button != Some(MouseButton::Left) {
            migpad_ui::show_tab_drop(None, cx);
            #[cfg(target_os = "macos")]
            crate::native_window::end_dragged_tab();
            return;
        }
        // GPUI repeats the last move while the pointer rests.
        let position = event.event.position;
        if self.tab_dragged_at.replace(position) == Some(position) {
            return;
        }
        let outside = !Bounds::new(Point::default(), window.viewport_size()).contains(&position);
        // The title bar of the window is outside of its content, but the tab is still over the
        // window: let go of there, it tears off as over its text, and GPUI draws it.
        #[cfg(target_os = "macos")]
        let outside = outside && crate::native_window::pointer_in(window).is_none();
        let drop = outside.then(|| windows::tab_drop(position, window, cx));
        let over = match &drop {
            Some(TabDrop::Into(target, index)) => Some((target.window_id(), *index)),
            _ => None,
        };
        migpad_ui::show_tab_drop(over, cx);
        #[cfg(target_os = "macos")]
        match drop {
            Some(TabDrop::Into(..)) => crate::native_window::show_dragged_tab(dragged.title(), cx),
            Some(TabDrop::Apart(_)) if self.tabs.len() > 1 => {
                crate::native_window::show_dragged_tab(dragged.title(), cx)
            }
            _ => crate::native_window::hide_dragged_tab(),
        }
    }

    /// A tab let go of outside the window. The button comes back to this window wherever it is let
    /// go of — AppKit, X11 and Windows give it to the window it was pressed in — which finds the
    /// window under the pointer itself: the tab goes to its bar, or to a window of its own where no
    /// window of MigPad is.
    fn tab_released_outside(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Outside of the root, a release may still be in the window: over a menu or a question.
        let inside = Bounds::new(Point::default(), window.viewport_size()).contains(&event.position);
        if inside || !cx.has_active_drag() {
            return;
        }
        let Some(dragged) = migpad_ui::take_dragged_tab(cx) else { return };
        if dragged.source_window() != self.window_id {
            return;
        }
        match windows::tab_drop(event.position, window, cx) {
            TabDrop::Into(target, index) => {
                // Once this window is done with the event: the other one takes the tab from it, and
                // the keyboard, which the button never went to.
                cx.defer(move |cx| {
                    let _ = target.update(cx, |workspace, window, cx| {
                        workspace.receive_tab(&dragged, index, window, cx);
                        window.activate_window();
                    });
                });
            }
            TabDrop::Apart(at) if self.tabs.len() > 1 => {
                let Some(tab) = self.extract_tab_by_document(dragged.document_id(), window, cx) else { return };
                let bounds = Bounds::new(windows::apart_origin(at, cx), window.viewport_size());
                cx.defer(move |cx| {
                    windows::open_window_with(vec![tab], Vec::new(), Some((WindowBounds::Windowed(bounds), None)), cx);
                });
            }
            TabDrop::Apart(_) | TabDrop::Stays => {}
        }
    }

    /// Opens what closed `index`-th from the last — the last is 0 — again: a tab here, or a closed
    /// window as a window of its own.
    pub fn reopen_closed(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        match windows::take_closed(index, cx) {
            Some(Closed::Tab(tab)) => self.reopen(tab, window, cx),
            // Once this window is done with the action: a new window is placed and numbered by it.
            Some(Closed::Window { tabs, active }) => cx.defer(move |cx| {
                windows::reopen_window(tabs, active, cx);
            }),
            None => {}
        }
    }

    /// Opens a recent file: in the encoding it had and with the selection where it was, or brings
    /// it forward where it is open. A file that is not there any more leaves the list.
    pub fn open_recent(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = recent::find(path, cx) else { return };
        if !file.path.exists() {
            recent::forget(&file.path, cx);
            return self.notify(notices::recent_gone(&recent::label(&file.path)), cx);
        }
        if let Some(index) = self.find(&file.path, cx) {
            return self.activate(index, window, cx);
        }
        if windows::activate_open(&file.path, cx) {
            return;
        }
        match windows::open_recent(&file, cx) {
            Opening::Document(document, loading) => {
                self.add_tab(ForTab::new(document, loading, Some(file.selection)), window, cx)
            }
            Opening::Failed(notice) => self.notify(notice, cx),
        }
    }

    /// Opens a closed tab again, where its file is open if a window has it: there the kept changes
    /// take the place of a tab without changes, or come next to one with changes of its own.
    pub fn reopen(&mut self, closed: ClosedTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = closed.path.clone() {
            if let Some(index) = self.find(&path, cx) {
                return self.reopen_over(index, closed, window, cx);
            }
            if let Some((other, _)) = windows::find_open(&path, cx) {
                let _ = other.update(cx, |workspace, window, cx| {
                    workspace.reopen(closed, window, cx);
                    window.activate_window();
                });
                return;
            }
        }
        match windows::reopening(closed, cx) {
            Reopening::Tab(tab) => self.add_tab(tab, window, cx),
            Reopening::Failed(notice) => self.notify(notice, cx),
            Reopening::Nothing => {}
        }
    }

    /// Opens a closed tab whose file is open in the tab at `index`.
    fn reopen_over(&mut self, index: usize, closed: ClosedTab, window: &mut Window, cx: &mut Context<Self>) {
        if closed.document.is_none() && closed.journal.is_none() {
            return self.activate(index, window, cx);
        }
        let tab = match windows::reopening(closed, cx) {
            Reopening::Tab(tab) => tab,
            Reopening::Failed(notice) => return self.notify_tab(index, notice, cx),
            Reopening::Nothing => return self.activate(index, window, cx),
        };
        let open_has_changes = self.tabs.get(index).is_some_and(|tab| tab.document.read(cx).is_modified());
        if open_has_changes {
            return self.add_tab(tab, window, cx);
        }
        // In its place, pinned and showing its page or its text as it was.
        let open = self.tabs.get(index).map(|open| (open.pinned, open.previewing));
        let previewing = open.map(|(_, previewing)| previewing);
        let mut replaced = Tab::new(tab.document, None, tab.loading, tab.encoding_chosen, previewing, window, cx);
        replaced.pinned = open.is_some_and(|(pinned, _)| pinned);
        // The document replaced had no changes: it goes with its journal.
        let gone = self.tabs.replace(index, replaced);
        gone.document.update(cx, |doc, _| doc.remove_journal());
        self.settle(index, tab.selection, tab.notice, window, cx);
        self.activate(index, window, cx);
    }

    /// Reads the file of the tab at `index` again, the caret where it was: in `encoding` — Reopen
    /// with Encoding, which is a choice — or as it was read — Load from Disk: in the encoding chosen
    /// for it, or guessed anew. The text of the tab, if it has changes, goes among the closed tabs:
    /// it is not lost, and Reopen with Encoding says so; Load from Disk was asked to drop them. A
    /// file that is not there any more leaves the tab as it is.
    fn read_again(&mut self, index: usize, encoding: Option<Encoding>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else { return };
        let doc = tab.document.read(cx);
        let Some(path) = doc.path.clone() else { return };
        if !path.exists() {
            let notice = notices::gone_from_disk(&Self::tab_title(tab, cx));
            return self.notify_tab(index, notice, cx);
        }
        let chosen = encoding.is_some() || tab.encoding_chosen;
        let (pinned, previewing, following) = (tab.pinned, tab.previewing, tab.following);
        // A tab that follows its file goes on following it; at its end, if the caret was.
        let at_end = following && tab.at_end(cx);
        let open_as = match encoding.or(tab.encoding_chosen.then_some(doc.format.encoding)) {
            Some(encoding) => OpenAs::Encoding(encoding),
            None => OpenAs::Detect { tld: None },
        };
        let selection = tab.kept_selection(cx);
        let changes = tab.has_changes(cx);
        let document = changes.then(|| tab.document.clone());
        let kept = tab.encoding_chosen.then_some(doc.format.encoding);
        let mine =
            ClosedTab { document, journal: None, path: Some(path.clone()), encoding: kept, selection, pinned: false };
        let told = (changes && encoding.is_some()).then(|| notices::changes_kept(&Self::tab_title(tab, cx)));
        match windows::open_file_as(&path, open_as, cx) {
            Opening::Document(document, loading) => {
                let mut replaced = Tab::new(document, None, loading, chosen, Some(previewing), window, cx);
                replaced.pinned = pinned;
                self.tabs.replace(index, replaced);
                windows::remember_tab(mine, cx);
                self.settle(index, Some(selection), told, window, cx);
                if following {
                    self.start_following(index, at_end, window, cx);
                }
                self.activate(index, window, cx);
            }
            Opening::Failed(notice) => self.notify_tab(index, notice, cx),
        }
    }

    /// Compares the files of the documents with what they were when read or saved, in the
    /// background, and acts on those that other programs changed or removed.
    fn check_files(&mut self, cx: &mut Context<Self>) {
        let files: Vec<(EntityId, PathBuf, Option<Fingerprint>)> = self
            .tabs
            .iter()
            // A file followed is looked at all the time.
            .filter(|tab| !tab.following)
            .filter_map(|tab| {
                let doc = tab.document.read(cx);
                (!doc.is_preview()).then(|| Some((tab.document.entity_id(), doc.path.clone()?, doc.disk)))?
            })
            .collect();
        if files.is_empty() {
            return;
        }
        let check = cx.background_spawn(async move {
            files.into_iter().map(|(id, path, known)| (id, known, Fingerprint::of_path(&path))).collect::<Vec<_>>()
        });
        self.file_check = Some(cx.spawn(async move |workspace, cx| {
            let checked = check.await;
            let _ = workspace.update(cx, |workspace, cx| workspace.files_checked(checked, cx));
        }));
    }

    /// What [`Workspace::check_files`] found: a document without changes whose file changed is
    /// read again, one with changes tells; a file that is gone is marked on its tab.
    fn files_checked(
        &mut self,
        checked: Vec<(EntityId, Option<Fingerprint>, std::io::Result<Fingerprint>)>,
        cx: &mut Context<Self>,
    ) {
        for (document, known, now) in checked {
            let Some(index) = self.tab_of(document) else { continue };
            let Some(tab) = self.tabs.get_mut(index) else { continue };
            let now = match now {
                Ok(now) => now,
                // A file that was there when it was read or saved; a new one is not yet.
                // The text is the only copy now: it has changes to save, which closing asks about and
                // the next start brings back.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if known.is_some() && !tab.missing {
                        tab.missing = true;
                        tab.document.update(cx, |doc, cx| {
                            doc.keep_over_file(None);
                            cx.notify();
                        });
                    }
                    continue;
                }
                Err(_) => continue,
            };
            if std::mem::take(&mut tab.missing) {
                cx.notify();
            }
            // Changed since this check began: nothing to tell about the file as it was.
            if Some(now) == known || tab.document.read(cx).disk != known {
                continue;
            }
            if tab.document.read(cx).is_modified() {
                self.tell_changed(index, cx);
            } else {
                self.reload(index, None, cx);
            }
        }
    }

    /// Tells over the text of the tab at `index` that another program changed its file while it
    /// has changes of its own — once.
    fn tell_changed(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else { return };
        if tab.notices.iter().any(|(_, notice)| notice.topic == Some(Topic::Disk)) {
            return;
        }
        let notice = notices::changed_on_disk(&Self::tab_title(tab, cx));
        self.notify_tab(index, notice, cx);
    }

    /// Reads the file of the tab at `index` again, in the background, into its document: the view
    /// keeps the caret and the scroll. If the document gets changes meanwhile, they stay and the
    /// tab tells of the file instead. The file is read in the encoding chosen for it; in `kept`,
    /// unless a byte order mark tells another; or in one guessed anew: another program may have
    /// written it in another one.
    fn reload(&mut self, index: usize, kept: Option<Encoding>, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else { return };
        let Some(path) = tab.document.read(cx).path.clone() else { return };
        tab.reloading = true;
        let document = tab.document.clone();
        // Saved meanwhile, the document is not the one read over.
        let disk = document.read(cx).disk;
        let journals = journals::dir(cx);
        let open_as = match (tab.encoding_chosen, kept) {
            (true, _) => OpenAs::Encoding(document.read(cx).format.encoding),
            (false, Some(kept)) => OpenAs::Kept(kept),
            (false, None) => OpenAs::Detect { tld: None },
        };
        let read = cx.background_spawn({
            let path = path.clone();
            async move {
                match open(&path, open_as)? {
                    Opened::Complete(doc) => Ok(doc),
                    Opened::Partial { loader, .. } => loader.load(),
                }
            }
        });
        cx.spawn(async move |workspace, cx| {
            let read = read.await;
            let _ = workspace.update(cx, |workspace, cx| {
                let Some(index) = workspace.tab_of(document.entity_id()) else { return };
                if let Some(tab) = workspace.tabs.get_mut(index) {
                    tab.reloading = false;
                }
                let mut loaded = match read {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        // Followed, the file is found replaced and read again at the next look —
                        // it may have been cut short meanwhile — but not without end.
                        let retry = workspace.tabs.get_mut(index).filter(|tab| tab.following).map(|tab| {
                            tab.failed_reloads += 1;
                            tab.failed_reloads < FAILED_RELOADS
                        });
                        match retry {
                            Some(true) => return,
                            Some(false) => workspace.stop_following(index, cx),
                            None => {}
                        }
                        return workspace.notify_tab(index, notices::open_failed(&path, &error), cx);
                    }
                };
                let replaced = document.update(cx, |doc, cx| {
                    if doc.path.as_deref() != Some(path.as_path()) || doc.disk != disk {
                        return None;
                    }
                    if doc.is_modified() {
                        return Some(false);
                    }
                    doc.remove_journal();
                    if let Some(dir) = journals {
                        loaded.journal_in(dir);
                    }
                    // A document followed stays read only.
                    loaded.set_read_only(doc.is_read_only());
                    *doc = loaded;
                    cx.notify();
                    Some(true)
                });
                match replaced {
                    // The text of the file may have bytes lost in reading.
                    Some(true) => {
                        if let Some(tab) = workspace.tabs.get_mut(index) {
                            tab.losses_checked = false;
                            tab.failed_reloads = 0;
                            tab.learn_encoding(cx);
                        }
                        // The file read now tells its own.
                        workspace.clear_notices(index, Topic::Losses, cx);
                        workspace.check_losses(index, cx);
                    }
                    Some(false) => workspace.tell_changed(index, cx),
                    // Saved, or saved elsewhere, meanwhile: the next check compares again.
                    None => {}
                }
            });
        })
        .detach();
    }

    /// The text of the tab at `index` stays over its file changed by another program: saving
    /// writes it over that.
    fn keep_mine(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else { return };
        tab.document.update(cx, |doc, cx| {
            let disk = doc.path.as_deref().and_then(|path| Fingerprint::of_path(path).ok());
            doc.keep_over_file(disk);
            cx.notify();
        });
    }

    /// The index of the active tab.
    pub fn active_index(&self) -> usize {
        self.tabs.active_index()
    }

    /// Whether the document of the active tab takes edits: not a file still loading, nor one
    /// followed.
    pub fn editable(&self, cx: &App) -> bool {
        let doc = self.document().read(cx);
        !doc.is_preview() && !doc.is_read_only()
    }

    /// Whether the tab at `index` follows its file.
    pub fn is_following(&self, index: usize) -> bool {
        self.tabs.get(index).is_some_and(|tab| tab.following)
    }

    /// Whether the tab at `index` can start or stop following its file: it has one, which is
    /// there, and no changes of its own that what is added to the file would go over.
    pub fn can_follow(&self, index: usize, cx: &App) -> bool {
        self.tabs.get(index).is_some_and(|tab| {
            let doc = tab.document.read(cx);
            tab.following || (doc.path.is_some() && doc.disk.is_some() && !tab.has_changes(cx))
        })
    }

    /// Follows the file of the tab at `index` from its end, as `tail -f` does, or stops following
    /// it. A document with changes does not follow its file: that is told.
    pub fn toggle_following(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else { return };
        if tab.following {
            // The document takes edits now: it is to have all of the file first, in its encoding.
            // One still loading gets it from the loading; a file not there for the moment — a log
            // rotated — is not read, and the check of the files tells if it stays away.
            let doc = tab.document.read(cx);
            let behind = tab.behind.is_some() && tab.behind == doc.disk;
            let now = doc.path.as_deref().and_then(|path| Fingerprint::of_path(path).ok());
            let grown = now.is_some_and(|now| Some(now) != doc.disk);
            let (read, encoding) = (!doc.is_preview() && now.is_some(), doc.format.encoding);
            self.stop_following(index, cx);
            if read && (behind || grown) {
                self.reload(index, Some(encoding), cx);
            }
        } else if tab.document.read(cx).path.is_some() {
            if tab.has_changes(cx) {
                let notice = notices::follow_changes(&Self::tab_title(tab, cx));
                return self.notify_tab(index, notice, cx);
            }
            self.start_following(index, true, window, cx);
        }
    }

    /// Starts following the file of the tab at `index`: its document is read only meanwhile, and
    /// what is added to the file goes on its end. With `to_end`, the caret goes to the end, once
    /// the file has loaded.
    fn start_following(&mut self, index: usize, to_end: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else { return };
        // A file that is there; and what is added to it would go over changes of the document.
        let doc = tab.document.read(cx);
        if tab.has_changes(cx) || doc.path.is_none() || doc.disk.is_none() {
            return;
        }
        tab.following = true;
        (tab.failed_looks, tab.failed_reloads, tab.behind, tab.follow_encoding) = (0, 0, None, None);
        tab.learn_on_load = tab.document.read(cx).is_preview();
        tab.learn_encoding(cx);
        tab.document.update(cx, |doc, cx| {
            doc.set_read_only(true);
            cx.notify();
        });
        if to_end {
            // In place of where the view was to go once the file has loaded.
            tab.pending_selection = None;
            tab.pending_place = None;
            if tab.document.read(cx).is_preview() {
                tab.pending_end = Some(Pending::new(true, &tab.editor, cx));
            } else {
                tab.to_end(true, window, cx);
            }
        }
        let document = tab.document.entity_id();
        tab.follow = Some(cx.spawn_in(window, async move |workspace, cx| {
            let mut follower: Option<Follower> = None;
            let mut wait = true;
            loop {
                if wait {
                    cx.background_executor().timer(FOLLOW_INTERVAL).await;
                }
                let file = workspace.update(cx, |workspace, cx| workspace.followed_file(document, follower.take(), cx));
                let mut current = match file {
                    Ok(Followed::File(current)) => current,
                    Ok(Followed::Wait(waiting)) => {
                        (follower, wait) = (waiting, true);
                        continue;
                    }
                    Ok(Followed::Stop) | Err(_) => break,
                };
                let (current, change) = cx
                    .background_spawn(async move {
                        let change = current.poll();
                        (current, change)
                    })
                    .await;
                follower = Some(current);
                // Much was added: the rest is read at once.
                wait = !matches!(&change, Ok(Change::Appended(appended)) if appended.more);
                let followed = workspace
                    .update_in(cx, |workspace, window, cx| workspace.file_followed(document, change, window, cx));
                if !matches!(followed, Ok(true)) {
                    break;
                }
            }
        }));
        // Not written while followed: a save that failed is not to be done over.
        self.clear_notices(index, Topic::Save, cx);
        refresh_menus(cx);
        cx.notify();
    }

    /// Stops following the file of the tab at `index`: its document takes edits again.
    fn stop_following(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else { return };
        tab.following = false;
        tab.follow = None;
        tab.pending_end = None;
        tab.behind = None;
        tab.document.update(cx, |doc, cx| {
            doc.set_read_only(false);
            cx.notify();
        });
        refresh_menus(cx);
        cx.notify();
    }

    /// What follows the file of the tab of `document`: `follower`, if it reads on from where the
    /// document has the file, or another that does — the document was read again, saved, or
    /// reopened in another encoding.
    /// A document that has no file to follow on from — its file is not there any more, or did
    /// not load to the end — is no longer followed.
    fn followed_file(&mut self, document: EntityId, follower: Option<Follower>, cx: &mut Context<Self>) -> Followed {
        let Some(index) = self.tab_of(document) else { return Followed::Stop };
        let Some(tab) = self.tabs.get(index).filter(|tab| tab.following) else { return Followed::Stop };
        let doc = tab.document.read(cx);
        let follower = if doc.is_preview() || tab.reloading {
            let ended = doc.is_preview() && tab.loading.as_ref().is_some_and(|loading| loading.stopped.get());
            if !ended {
                return Followed::Wait(follower);
            }
            None
        } else {
            let follows = |follower: &Follower| match (&doc.path, doc.disk) {
                (Some(path), Some(disk)) => follower.follows(path, doc.format, disk),
                _ => false,
            };
            follower.filter(follows).or_else(|| Follower::for_document(doc))
        };
        match follower {
            Some(follower) => Followed::File(follower),
            None => {
                self.stop_following(index, cx);
                Followed::Stop
            }
        }
    }

    /// What a look at the file that the tab of `document` follows found: what was added goes on
    /// its end — the view goes with it if the caret was at the end — a file replaced is read
    /// anew, one removed is no longer followed. Tells whether to go on following it.
    fn file_followed(
        &mut self,
        document: EntityId,
        change: std::io::Result<Change>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.tab_of(document) else { return false };
        let Some(tab) = self.tabs.get_mut(index).filter(|tab| tab.following) else { return false };
        // An error may be for a moment — the program that writes the file holds it — but not
        // without end.
        let change = match change {
            Ok(change) => change,
            Err(error) => {
                tab.failed_looks += 1;
                if tab.failed_looks < FAILED_LOOKS {
                    return true;
                }
                let path = tab.document.read(cx).path.clone().unwrap_or_default();
                self.stop_following(index, cx);
                self.notify_tab(index, notices::open_failed(&path, &OpenError::Io(error)), cx);
                return false;
            }
        };
        tab.failed_looks = 0;
        // A caret at the end stays at the end. The view goes with it if it showed the caret — not
        // scrolled away from it to read.
        let at_end = tab.at_end(cx);
        let reveal = at_end && tab.editor.read(cx).caret_in_view();
        match change {
            Change::None => true,
            Change::Appended(appended) => {
                let added = tab.document.update(cx, |doc, cx| {
                    let added = doc.append_from_file(&appended).map(|()| !appended.text.is_empty());
                    if added == Ok(true) {
                        cx.notify();
                    }
                    added
                });
                match added {
                    Ok(shows) => {
                        tab.behind = (appended.more || appended.held).then_some(appended.disk);
                        if shows && at_end {
                            tab.to_end(reveal, window, cx);
                        }
                        true
                    }
                    Err(EditError::TooLong) => {
                        self.stop_following_too_long(index, cx);
                        false
                    }
                    // Changes of its own, which what is added would go over.
                    Err(EditError::Changed) if tab.has_changes(cx) => {
                        let notice = notices::follow_changes(&Self::tab_title(tab, cx));
                        self.stop_following(index, cx);
                        self.notify_tab(index, notice, cx);
                        false
                    }
                    // The document read the file again meanwhile: the next look starts from there.
                    Err(_) => true,
                }
            }
            Change::Replaced => {
                // Once read anew, the caret goes to its end again.
                if at_end && let Some(tab) = self.tabs.get_mut(index) {
                    tab.pending_end = Some(Pending::new(reveal, &tab.editor, cx));
                }
                let encoding = self.tabs.get(index).and_then(|tab| tab.follow_encoding);
                self.reload(index, encoding, cx);
                true
            }
            Change::TooLong => {
                self.stop_following_too_long(index, cx);
                false
            }
            // As when another program removes a file not followed.
            Change::Deleted => {
                self.stop_following(index, cx);
                self.check_files(cx);
                false
            }
        }
    }

    /// The file of the tab at `index` has grown beyond what a document holds: it is no longer
    /// followed, which is told.
    fn stop_following_too_long(&mut self, index: usize, cx: &mut Context<Self>) {
        self.stop_following(index, cx);
        if let Some(tab) = self.tabs.get(index) {
            let notice = notices::follow_too_long(&Self::tab_title(tab, cx));
            self.notify_tab(index, notice, cx);
        }
    }

    /// The window as the session keeps it.
    fn window_state(&self, cx: &App) -> WindowState {
        let tabs = self
            .tabs
            .iter()
            .map(|tab| {
                let doc = tab.document.read(cx);
                let selection = tab.kept_selection(cx);
                let encoding = tab.encoding_chosen.then_some(doc.format.encoding).filter(|_| doc.path.is_some());
                TabState {
                    document: Some(doc.id()),
                    path: doc.path.clone(),
                    encoding,
                    selection,
                    pinned: tab.pinned,
                    following: tab.following,
                    at_end: tab.following && tab.at_end(cx),
                }
            })
            .collect();
        let (bounds, mode, display) = self.place.clone();
        WindowState { bounds, mode, display, tabs, active: self.tabs.active_index() }
    }

    /// Tells the session how the window is now.
    fn record_session(&self, cx: &mut App) {
        session::record(self.window_id, self.window_state(cx), cx);
    }

    /// The name of the document of a tab: its file, or "Untitled 2".
    fn tab_title(tab: &Tab, cx: &App) -> String {
        match (&tab.document.read(cx).path, tab.untitled) {
            (Some(path), _) => {
                path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
            }
            (None, Some(number)) if number > 1 => format!("{} {number}", tr(Key::FileUntitled)),
            (None, _) => tr(Key::FileUntitled).to_owned(),
        }
    }

    /// Shows the name of the active document in the title of the window, and whether it has changes
    /// to save: on macOS a dot in the close button, elsewhere an asterisk.
    fn update_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tabs.active();
        let doc = tab.document.read(cx);
        let title = Title { name: Self::tab_title(tab, cx), modified: doc.is_modified(), path: doc.path.clone() };
        if title == self.title {
            return;
        }
        let renamed = title.name != self.title.name;
        if cfg!(target_os = "macos") {
            window.set_window_title(&title.name);
            window.set_window_edited(title.modified);
        } else {
            let mark = if title.modified { "*" } else { "" };
            window.set_window_title(&format!("{mark}{} — MigPad", title.name));
        }
        window.set_document_path(title.path.as_deref());
        self.title = title;
        if renamed {
            // The list of windows in the Window menu shows the new name.
            refresh_menus(cx);
        }
    }

    /// A document of the window has changed: its text, or its file, or it has loaded.
    fn document_changed(&mut self, document: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        self.revision += 1;
        if let Some(index) = self.tab_of(document) {
            let tab = self.tabs.get_mut(index).expect("found above");
            // Loaded, or read again, the document of a file followed is read only as the one before.
            if tab.following && !tab.document.read(cx).is_read_only() {
                tab.document.update(cx, |doc, _| doc.set_read_only(true));
            }
            let loaded = !tab.document.read(cx).is_preview();
            if loaded && std::mem::take(&mut tab.learn_on_load) {
                tab.learn_encoding(cx);
            }
            // A reopened tab goes back to where it was once its file has loaded, and the caret to
            // the place it was sent to — unless the selection has moved meanwhile.
            if loaded
                && let Some(selection) = tab.pending_selection.take().and_then(|pending| pending.still(&tab.editor, cx))
            {
                tab.editor.update(cx, |editor, cx| editor.select(selection, window, cx));
            }
            if loaded
                && let Some((line, column)) =
                    tab.pending_place.take().and_then(|pending| pending.still(&tab.editor, cx))
            {
                let editor = tab.editor.clone();
                let pos = editor.read(cx).position_at(line, column, cx);
                editor.update(cx, |editor, cx| editor.select_centered(Selection::caret(pos), window, cx));
            }
            let tab = self.tabs.get_mut(index).expect("found above");
            if loaded
                && !tab.reloading
                && let Some(reveal) = tab.pending_end.take().and_then(|pending| pending.still(&tab.editor, cx))
            {
                tab.to_end(reveal, window, cx);
            }
            self.check_losses(index, cx);
            self.journal_changed(index, cx);
            // A document saved as another kind of file shows its text, which has the keyboard.
            let tab = self.tabs.get_mut(index).expect("found above");
            if tab.previewing && !is_markdown(tab.document.read(cx).path.as_deref()) {
                tab.previewing = false;
                if index == self.tabs.active_index() {
                    self.focus_content(window, cx);
                    refresh_menus(cx);
                }
            }
            // The page follows the text: loaded, read again, changed by another program — but that
            // of a large file, which is made again only when asked, or once it has loaded.
            let tab = self.tabs.get(index).expect("found above");
            if !tab.document.read(cx).is_large() || tab.preview_pending {
                self.refresh_preview(index, cx);
            }
        }
        self.update_title(window, cx);
        // The check marks of the encodings and the line breaks follow the document in view, its
        // format changed by undo, reading again or loading too.
        let active = self.document();
        let format = (active.entity_id(), active.read(cx).format);
        if active.entity_id() == document && self.menu_format != Some(format) && window.is_window_active() {
            self.menu_format = Some(format);
            refresh_menus(cx);
        }
        cx.notify();
    }

    /// After a change of the document of the tab at `index`: its journal reaches the disk a moment
    /// after the last edit, and an error that stopped it is told.
    fn journal_changed(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else { return };
        let document = tab.document.downgrade();
        tab.journal_sync = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(journals::SYNC_DELAY).await;
            if let Some(document) = document.upgrade() {
                cx.update(|cx| journals::sync(&document, cx));
            }
        }));
        let Some(error) = tab.document.update(cx, |doc, _| doc.take_journal_error()) else { return };
        let notice = notices::journal_failed(&Self::tab_title(tab, cx), &error);
        self.notify_tab(index, notice, cx);
    }

    /// Files dragged from another program over the window: they open once dropped. The drop itself
    /// is taken in [`Workspace::drop_files`], since GPUI does not drop on an element after typing.
    fn drag_files(&mut self, event: &DragMoveEvent<ExternalPaths>, cx: &mut Context<Self>) {
        self.dragged_files = Some(event.drag(cx).paths().to_vec());
    }

    fn drop_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(paths) = self.dragged_files.take() else { return };
        if cx.stop_active_drag(window) {
            self.open_paths(&paths, window, cx);
        }
    }

    /// The notifications of the active tab.
    fn notification_bars(&self, cx: &mut Context<Self>) -> Vec<NotificationBar> {
        let tab = self.tabs.active();
        let document = tab.document.entity_id();
        tab.notices
            .iter()
            .map(|(id, notice)| {
                let (workspace, id) = (cx.entity().downgrade(), *id);
                let actions = notice.actions.iter().enumerate().map(|(i, &action)| {
                    let workspace = workspace.clone();
                    Button::new(SharedString::from(format!("notice-{id}-{i}")), action.label()).on_click(
                        move |_, window, cx| {
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.run_notice_action(document, id, action, window, cx)
                            });
                        },
                    )
                });
                let bar = NotificationBar::new(("notice", id), notice.severity, notice.message.clone());
                actions.fold(bar, NotificationBar::action).on_close(tr(Key::NoticeClose), move |_, cx| {
                    let _ = workspace.update(cx, |workspace, cx| workspace.close_notice(document, id, cx));
                })
            })
            .collect()
    }

    /// The characters of the selection of the active tab, or `None` while a long one is counted a
    /// part a frame.
    fn selection_chars(&mut self, cx: &mut Context<Self>) -> Option<Option<usize>> {
        let tab = self.tabs.active();
        let selection = tab.editor.read(cx).selection();
        let range = selection.anchor.min(selection.head)..selection.anchor.max(selection.head);
        if range.is_empty() {
            self.selection_count = None;
            return None;
        }
        let key = (tab.document.entity_id(), range.clone(), self.revision);
        if let Some(count) = &self.selection_count
            && count.key == key
        {
            return Some(count.done());
        }
        let text = tab.document.read(cx).text();
        if range.len() <= COUNT_STEP {
            let chars = count_chars(text, range.clone());
            self.selection_count = Some(SelectionCount { key, counted_to: range.end, chars, _task: None });
            return Some(Some(chars));
        }
        let task = cx.spawn(async move |workspace, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(1)).await;
                let done = workspace.update(cx, |workspace, cx| workspace.count_selection_step(cx));
                if done.unwrap_or(true) {
                    break;
                }
            }
        });
        self.selection_count = Some(SelectionCount { key, counted_to: range.start, chars: 0, _task: Some(task) });
        Some(None)
    }

    /// Counts the next part of a long selection; returns whether the count is over: done, or stale.
    fn count_selection_step(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(count) = &mut self.selection_count else { return true };
        let (document, _, revision) = count.key.clone();
        let Some(tab) = self.tabs.iter().find(|tab| tab.document.entity_id() == document) else { return true };
        if revision != self.revision {
            return true;
        }
        let done = count.step(tab.document.read(cx).text());
        if done {
            cx.notify();
        }
        done
    }

    fn status_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> migpad_ui::StatusBar {
        let previewing = self.previewing(cx);
        let block_dims = self.tabs.active().editor.read(cx).block_dimensions(cx).filter(|_| !previewing);
        let selection = if block_dims.is_some() || previewing { None } else { self.selection_chars(cx) };
        let tab = self.tabs.active();
        // A page has no caret.
        let caret = (!previewing).then(|| tab.editor.read(cx).caret_position(cx));
        if caret.is_some_and(|caret| caret.1.is_none()) {
            // The column of a caret far into a long line is found a part a frame.
            window.request_animation_frame();
        }
        let (encoding, line_ending) = (cx.weak_entity(), cx.weak_entity());
        let menus = status::Menus {
            encoding: Box::new(move |position, window, cx| {
                let _ = encoding.update(cx, |workspace, cx| workspace.open_encoding_menu(position, window, cx));
            }),
            line_ending: Box::new(move |position, window, cx| {
                let _ = line_ending.update(cx, |workspace, cx| workspace.open_line_ending_menu(position, window, cx));
            }),
        };
        let doc = tab.document.read(cx);
        status::status_bar(doc, caret, selection, block_dims, tab.loading.as_ref(), tab.following, Some(menus))
    }

    /// The menu of the encoding in the status bar: Reopen with Encoding and Save with Encoding.
    fn open_encoding_menu(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let submenu = |label: Key, items| ItemSpec::Submenu {
            label: tr(label).into(),
            mnemonic: mnemonic(label),
            enabled: true,
            items: commands::own_items(items),
        };
        let items = vec![
            submenu(Key::FormatReopen, format::reopen_items(Some(self), cx)),
            submenu(Key::FormatSave, format::save_items(Some(self), cx)),
        ];
        self.show_menu(items, position, false, None, window, cx);
    }

    /// The menu of the line breaks in the status bar: those of Edit ▸ Line Endings.
    fn open_line_ending_menu(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let items = cx.global::<Registry>().command_items(&format::LINE_ENDINGS, self, cx);
        self.show_menu(items, position, false, None, window, cx);
    }

    /// The bar of tabs, shown even with one tab; its button opens a new tab, as File > New does.
    fn tab_bar(&self, window: &Window, cx: &mut Context<Self>) -> TabBar {
        let tabs = self
            .tabs
            .iter()
            .map(|tab| {
                let doc = tab.document.read(cx);
                // No path over a menu opened on the tab, where the pointer stays: Windows and Linux
                // draw menus in the window, under the tooltips.
                let path = doc.path.as_ref().filter(|_| self.context_menu.is_none());
                let tooltip = path.map(|path| match tab.missing {
                    true => fill(Key::FileMissing, &[("path", &path.display().to_string())]),
                    false => path.display().to_string(),
                });
                TabInfo {
                    document: tab.document.entity_id(),
                    title: Self::tab_title(tab, cx).into(),
                    tooltip: tooltip.map(SharedString::from),
                    modified: doc.is_modified(),
                    missing: tab.missing,
                    pinned: tab.pinned,
                }
            })
            .collect();
        let workspace = cx.entity().downgrade();
        let (select, close, moved, new, context, receive) =
            (workspace.clone(), workspace.clone(), workspace.clone(), workspace.clone(), workspace.clone(), workspace);
        let new_keys = keys::for_action(&NewTab, &self.focus_handle(cx), window).map(SharedString::from);
        TabBar::new(cx.entity_id(), self.window_id, tabs, self.tabs.active_index(), self.tab_scroll.clone())
            .close_label(tr(Key::FileCloseTab))
            .new_label(tr(Key::FileNew), new_keys)
            .on_select(move |index, window, cx| {
                let _ = select.update(cx, |workspace, cx| workspace.activate(index, window, cx));
            })
            .on_close(move |index, window, cx| {
                let _ = close.update(cx, |workspace, cx| workspace.close_tab(index, window, cx));
            })
            .on_move(move |(from, to), _, cx| {
                let _ = moved.update(cx, |workspace, cx| workspace.move_tab(from, to, cx));
            })
            .on_new(move |(), window, cx| {
                let _ = new.update(cx, |workspace, cx| workspace.new_tab(window, cx));
            })
            .on_context_menu(move |(index, position), window, cx| {
                let _ = context.update(cx, |workspace, cx| {
                    workspace.open_tab_context_menu(index, position, window, cx);
                });
            })
            .on_receive(move |(dragged, position), window, cx| {
                let _ = receive.update(cx, |workspace, cx| workspace.receive_tab(&dragged, position, window, cx));
            })
            .when_some(self.mode_switch(window, cx), |bar, switch| bar.trailing(switch))
    }

    /// The switch of a Markdown document between its page and its text, for the end of the tab bar.
    fn mode_switch(&self, window: &Window, cx: &mut Context<Self>) -> Option<Segmented> {
        if !self.is_markdown(cx) {
            return None;
        }
        let keys = keys::for_action(&ToggleMarkdownPreview, &self.focus_handle(cx), window).map(SharedString::from);
        let workspace = cx.weak_entity();
        let previewing = self.previewing(cx);
        let switch = Segmented::new(
            "markdown-mode",
            [tr(Key::MarkdownPreview), tr(Key::MarkdownText)],
            usize::from(!previewing),
        )
        .tooltip(tr(Key::MarkdownSwitchTip), keys)
        .on_choose(move |chosen, window, cx| {
            let _ = workspace.update(cx, |workspace, cx| {
                if (chosen == 0) != workspace.previewing(cx) {
                    workspace.toggle_markdown_preview(window, cx);
                }
            });
        });
        Some(switch)
    }
}

impl Tab {
    /// A tab of `document`; a Markdown document shows as a page or as its text as `previewing` tells,
    /// or as a page unless it is large.
    fn new(
        document: Entity<Document>,
        untitled: Option<u32>,
        loading: Option<Loading>,
        encoding_chosen: bool,
        previewing: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Tab {
        // The view shows the document as the settings have it: its font, wrapping, invisibles.
        let editor = cx.new(|cx| EditorView::new(document.clone(), window, cx));
        let observe = cx.observe_in(&document, window, |workspace, document, window, cx| {
            workspace.document_changed(document.entity_id(), window, cx)
        });
        let context_menu = cx.subscribe_in(&editor, window, |workspace, editor, event, window, cx| {
            workspace.open_context_menu(editor, event, window, cx)
        });
        // The status bar shows how far the file has loaded, a few times a second; a load that
        // stopped short is told over the text.
        let progress = loading.clone().map(|loading| {
            let (document, id) = (document.downgrade(), document.entity_id());
            cx.spawn(async move |workspace, cx| {
                loop {
                    cx.background_executor().timer(PROGRESS_TICK).await;
                    let failure = loading.failure.borrow().clone();
                    if let Some(notice) = failure {
                        let _ = workspace.update(cx, |workspace, cx| workspace.notify_document(id, notice, cx));
                        break;
                    }
                    let preview = document.read_with(cx, |doc, _| doc.is_preview()).unwrap_or(false);
                    if !preview || loading.stopped.get() || workspace.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            })
        });
        // A Markdown document shows as a page; a large one as its text, its page only when asked. The
        // page is made at once, so that it has the keyboard of a new window.
        let markdown = is_markdown(document.read(cx).path.as_deref());
        let previewing = markdown && previewing.unwrap_or_else(|| !document.read(cx).is_large());
        let preview = previewing.then(|| new_preview(window, cx));
        let preview_pending = preview.as_ref().is_some_and(|preview| !fill_preview(preview, &document, cx));
        Tab {
            document,
            editor,
            untitled,
            loading,
            pending_selection: None,
            pending_place: None,
            pending_end: None,
            notices: Vec::new(),
            pinned: false,
            discarded: false,
            losses_checked: false,
            journal_sync: None,
            missing: false,
            encoding_chosen,
            preview,
            previewing,
            preview_pending,
            following: false,
            follow: None,
            failed_looks: 0,
            failed_reloads: 0,
            behind: None,
            follow_encoding: None,
            learn_on_load: false,
            reloading: false,
            _observe: observe,
            _progress: progress,
            _context_menu: context_menu,
        }
    }

    /// Whether the document has changes to save, not dropped by the question on closing it.
    fn has_changes(&self, cx: &App) -> bool {
        !self.discarded && self.document.read(cx).is_modified()
    }

    /// Closes the tab: what is kept of it, see [`Tab::closed`]. A document not kept goes with its
    /// journal: what it had is in its file, or was dropped.
    fn close(&self, cx: &mut App) -> ClosedTab {
        let closed = self.closed(cx);
        // The recent files remember where it was and in which encoding.
        let doc = self.document.read(cx);
        if let Some(path) = doc.path.clone() {
            let encoding = doc.format.encoding;
            recent::closed(&path, encoding, closed.selection, cx);
        }
        if closed.document.is_none() {
            self.document.update(cx, |doc, _| doc.remove_journal());
        }
        closed
    }

    /// Keeps the encoding of the file followed, once its text tells it: a byte order mark, UTF-16,
    /// or characters of a legacy encoding before the end — of a character cut off at the end, a
    /// guess makes anything. UTF-8 without a mark tells itself again. Not the guess of the
    /// beginning shown while a file loads, which the whole text may change.
    fn learn_encoding(&mut self, cx: &App) {
        let doc = self.document.read(cx);
        // A chosen one is read in anyway.
        if !self.following || self.encoding_chosen || self.follow_encoding.is_some() || doc.is_preview() {
            return;
        }
        let Format { encoding, bom, .. } = doc.format;
        let text = doc.text();
        let before_end = text.len().saturating_sub(8);
        let told = bom
            || encoding.is_utf16()
            || (!encoding.is_utf8() && text.chunks(0..before_end).any(|chunk| !chunk.is_ascii()));
        if told {
            self.follow_encoding = Some(encoding);
        }
    }

    /// Whether the caret is at the end of the text, or goes there once the file has loaded.
    fn at_end(&self, cx: &App) -> bool {
        if self.pending_end.is_some_and(|pending| pending.still(&self.editor, cx).is_some()) {
            return true;
        }
        let (doc, editor) = (self.document.read(cx), self.editor.read(cx));
        !doc.is_preview() && !editor.is_block_selection() && editor.selection() == Selection::caret(doc.text().len())
    }

    /// Puts the caret at the end of the text; with `reveal`, the view goes there too.
    fn to_end(&self, reveal: bool, window: &mut Window, cx: &mut App) {
        let caret = Selection::caret(self.document.read(cx).text().len());
        self.editor.update(cx, |editor, cx| {
            if reveal {
                editor.select(caret, window, cx);
            } else {
                editor.select_in_place(caret, window, cx);
            }
        });
    }

    /// The selection the tab is to have: that it is to go back to once its file has loaded, or
    /// that of its view.
    fn kept_selection(&self, cx: &App) -> Selection {
        let pending = self.pending_selection.and_then(|pending| pending.still(&self.editor, cx));
        pending.unwrap_or_else(|| self.editor.read(cx).selection())
    }

    /// What is kept of the tab once it is closed: the document, if it has changes to save.
    fn closed(&self, cx: &App) -> ClosedTab {
        let doc = self.document.read(cx);
        ClosedTab {
            document: self.has_changes(cx).then(|| self.document.clone()),
            journal: None,
            path: doc.path.clone(),
            encoding: self.encoding_chosen.then_some(doc.format.encoding).filter(|_| doc.path.is_some()),
            selection: self.kept_selection(cx),
            pinned: self.pinned,
        }
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let tab = self.tabs.active();
        match &tab.preview {
            Some(preview) if self.previewing(cx) => preview.focus_handle(cx),
            _ => self.editor().focus_handle(cx),
        }
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Whatever changed in the window — tabs, documents, selections — the session hears of it.
        self.record_session(cx);
        let theme = theme(cx);
        if self.reveal_tab {
            // The bar scrolls once it knows its width: in the first frame it does not.
            self.tab_scroll.scroll_to_item(self.tabs.active_index());
            if self.tab_scroll.bounds().size.width > px(0.) {
                self.reveal_tab = false;
            } else {
                window.request_animation_frame();
            }
        }
        // The selection of the documents shows in full color while the find bar works on them, and
        // that of the text of a context menu while it is open, as the menu has the focus.
        let menu_of = self.context_menu.as_ref().map(|(_, target, _)| *target);
        for tab in self.tabs.iter() {
            let emphasized = self.find_shown || menu_of == Some(tab.editor.entity_id());
            if tab.editor.read(cx).is_emphasized() != emphasized {
                tab.editor.update(cx, |editor, cx| editor.set_emphasized(emphasized, cx));
            }
            // What the find bar found in the page shows in full color too.
            if let Some(preview) = &tab.preview
                && preview.read(cx).is_emphasized() != emphasized
            {
                preview.update(cx, |preview, cx| preview.set_emphasized(emphasized, cx));
            }
        }
        let handlers = cx.global::<Registry>().window_handlers();
        let tab_tearoff = cx.weak_entity();
        let root = div()
            .key_context("Workspace")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme.bar))
            .text_color(rgb(theme.text))
            .text_size(migpad_ui::text_size())
            .on_drag_move(
                cx.listener(|workspace, event: &DragMoveEvent<ExternalPaths>, _, cx| workspace.drag_files(event, cx)),
            )
            .on_drag_move(cx.listener(Self::tab_dragged))
            .on_drop(move |dragged: &DraggedTab, window, cx| {
                let _ = tab_tearoff.update(cx, |workspace, cx| workspace.tab_dropped_outside_bar(dragged, window, cx));
            })
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::tab_released_outside));
        let root = handlers.iter().fold(root, |root, handler| handler(root, cx));
        let root = match self.menu_bar.clone() {
            // Mouse only on macOS, where Option types characters.
            Some(menu_bar) if !view_options::menu_keys() => root.child(menu_bar),
            // Alt with a letter opens the menu with that mnemonic; Alt pressed and released alone
            // brings the keyboard to the menus; Alt held shows the mnemonics.
            Some(menu_bar) => {
                let (keys, modifiers, presses, wheel) =
                    (menu_bar.clone(), menu_bar.clone(), menu_bar.clone(), menu_bar.clone());
                root.capture_key_down(move |event, window, cx| {
                    keys.update(cx, |menu_bar, _| menu_bar.other_input());
                    let held = &event.keystroke.modifiers;
                    if held.alt && !held.control && !held.platform && !keys.read(cx).is_active() {
                        let opened =
                            keys.update(cx, |menu_bar, cx| menu_bar.open_by_mnemonic(&event.keystroke, window, cx));
                        if opened {
                            cx.stop_propagation();
                        }
                    }
                })
                .on_modifiers_changed(move |event, window, cx| {
                    modifiers.update(cx, |menu_bar, cx| menu_bar.modifiers_changed(&event.modifiers, window, cx));
                })
                .capture_any_mouse_down(move |_, _, cx| presses.update(cx, |menu_bar, _| menu_bar.other_input()))
                .on_scroll_wheel(move |_, _, cx| wheel.update(cx, |menu_bar, _| menu_bar.other_input()))
                .child(menu_bar)
            }
            None => root,
        };
        let status_bar = self.status_bar(window, cx);
        let content = match self.preview_of(self.tabs.active_index(), window, cx) {
            Some(preview) => preview.into_any_element(),
            None => self.editor().clone().into_any_element(),
        };
        if !self.drawn {
            // Once the first frame is drawn, the menus know which of their commands can act: until
            // then the window has no elements to ask.
            cx.on_next_frame(window, |workspace, _, cx| {
                workspace.drawn = true;
                cx.notify();
            });
        }
        // Files dropped on the window, whatever the input was before; a press forgets a drag that
        // left the window.
        let workspace = cx.weak_entity();
        let drops = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let (dropped, pressed) = (workspace.clone(), workspace);
                window.on_mouse_event(move |_: &MouseUpEvent, phase, window, cx| {
                    if phase == gpui::DispatchPhase::Capture {
                        let _ = dropped.update(cx, |workspace, cx| workspace.drop_files(window, cx));
                    }
                });
                window.on_mouse_event(move |_: &MouseDownEvent, phase, _, cx| {
                    if phase == gpui::DispatchPhase::Capture {
                        let _ = pressed.update(cx, |workspace, _| workspace.dragged_files = None);
                    }
                });
            },
        )
        .absolute()
        .size_0();
        root.child(self.tab_bar(window, cx))
            .children(self.notification_bars(cx))
            .children(self.find_bar_shown().cloned())
            .children(self.go_to_bar_shown().cloned())
            .children(self.context_menu.as_ref().map(|(menu, ..)| menu.clone()))
            .child(div().flex_1().min_h_0().child(content))
            .child(status_bar)
            .child(drops)
    }
}

/// A page for a Markdown document of this window: the files of its links open in tabs here.
fn new_preview(window: &mut Window, cx: &mut Context<Workspace>) -> Entity<MarkdownPreview> {
    let preview = cx.new(|cx| MarkdownPreview::new(tr(Key::MarkdownDiagramError).into(), cx));
    cx.subscribe_in(&preview, window, |workspace, _, event: &PreviewEvent, window, cx| match event {
        PreviewEvent::OpenFile(path) => workspace.open_paths(std::slice::from_ref(path), window, cx),
    })
    .detach();
    preview
}

/// Makes `preview` of the text of `document` as it is now; false if the file is still loading.
fn fill_preview(preview: &Entity<MarkdownPreview>, document: &Entity<Document>, cx: &mut App) -> bool {
    if document.read(cx).is_preview() {
        return false;
    }
    let (text, folder) = document.update(cx, |doc, _| {
        let folder = doc.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        (String::from_utf8_lossy(doc.contiguous_text()).into_owned(), folder)
    });
    preview.update(cx, |preview, cx| preview.set_markdown(text, folder, cx));
    true
}

/// Whether the file `path` is Markdown, by its extension.
fn is_markdown(path: Option<&Path>) -> bool {
    let extension = path.and_then(Path::extension).and_then(|extension| extension.to_str());
    extension.is_some_and(|extension| {
        ["md", "markdown", "mdown", "mkd", "mkdn"].iter().any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg("-R").arg(path).spawn().ok();
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer").arg(format!("/select,\"{}\"", path.display())).spawn().ok();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(parent) = path.parent() {
            std::process::Command::new("xdg-open").arg(parent).spawn().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_context_menu_grays_what_has_nothing_to_do() {
        let none = TextState { editable: true, empty: true, ..TextState::default() };
        let all = ["edit.undo", "edit.redo", "edit.cut", "edit.copy", "edit.paste", "edit.delete", "edit.select_all"];
        assert!(all.iter().all(|id| !none.can(id)), "an empty text without a selection, history or clipboard");
        let selected = TextState { selected: true, ..none };
        assert!(selected.can("edit.cut") && selected.can("edit.copy") && selected.can("edit.delete"));
        let full = TextState { selected: true, can_undo: true, can_redo: true, clipboard: true, ..none };
        assert!(all.iter().filter(|id| **id != "edit.select_all").all(|id| full.can(id)));
        // The preview of a file still loading: copying only.
        let preview = TextState { editable: false, ..full };
        let can: Vec<&str> = all.iter().copied().filter(|id| preview.can(id)).collect();
        assert_eq!(can, ["edit.copy"]);
        assert!(TextState { empty: false, ..none }.can("edit.select_all"));
    }
}
