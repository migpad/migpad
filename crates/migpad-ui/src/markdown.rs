//! The preview of a Markdown document: its blocks laid out as a page — headings, paragraphs,
//! lists, quotes, tables, code, images from files, Mermaid diagrams — in a list that lays out only
//! what is in view. Its text can be selected with the mouse and copied. A click on a link opens a
//! page of the web or a letter in the programs of the system, a file in a tab, and shows one named
//! by `file:` in the file manager; an anchor goes to its heading. The page loads nothing from the
//! network.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Read as _;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, Font, FontStyle,
    FontWeight, HighlightStyle, Hsla, Image, ImageFormat, ImageSource, InteractiveText, IntoElement, IsZero,
    KeyBinding, ListAlignment, ListOffset, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    OngoingScroll, PinchEvent, Pixels, Point, Render, ScrollHandle, ScrollWheelEvent, ShapedLine, SharedString, Size,
    StrikethroughStyle, StyledImage, StyledText, Task, TextLayout, TextRun, UnderlineStyle, Window, canvas, div, fill,
    img, list, point, prelude::*, px, relative, rgb, size,
};
use migpad_core::markdown::{self, Align, Block, Inline, Item, LinkTarget, Style, Text, mermaid};
use migpad_editor::actions::{Copy, SelectAll};
use migpad_editor::{EditorSettings, system_font};

use crate::theme::{Appearance, Theme, theme};
use crate::tooltip::Tooltip;

const CONTEXT: &str = "MarkdownPreview";

/// The most lines of a block of code the page lays out: a log pasted whole would take seconds a
/// frame. Copying takes it whole.
const CODE_LINES: usize = 2000;

/// The largest file an image is read from.
const PICTURE_SIZE: u64 = 32 << 20;

/// How many times a diagram is enlarged at most over its width on the page.
const MAX_ZOOM: f32 = 8.;

/// The width of the scroll bar of the page, as the editor has it; and the height of those of the
/// areas that scroll sideways.
const BAR: f32 = 12.;
const AREA_BAR: f32 = 10.;

/// The room on each side of the text of a cell of a table.
const CELL_PADDING: f32 = 12.;

/// The least width an image of a cell of a table shrinks to, and the width taken for one of a size
/// unknown.
const PICTURE_LEAST: f32 = 48.;
const PICTURE_UNKNOWN: f32 = 320.;

/// Up to how many blocks every block of the page is measured, for a thumb of the scroll bar as long
/// as the page is: when the width of the window changes, they are laid out again in one frame. A
/// longer document measures those in view.
const MEASURED_BLOCKS: usize = 1000;

/// The keys of the preview: copying, selecting all.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("secondary-c", Copy, Some(CONTEXT)),
        KeyBinding::new("secondary-a", SelectAll, Some(CONTEXT)),
    ]);
    if cfg!(not(target_os = "macos")) {
        cx.bind_keys([KeyBinding::new("ctrl-insert", Copy, Some(CONTEXT))]);
    }
}

/// What the preview asks of the window it is in.
pub enum PreviewEvent {
    /// To open in a tab the file of a link.
    OpenFile(PathBuf),
}

/// How soon a link followed again is the click of the same double click, which opens it once.
const DOUBLE_CLICK: Duration = Duration::from_millis(600);

/// A place in the text of the preview: a segment — a run of text drawn as one — and a byte in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    segment: usize,
    offset: usize,
}

/// The text of the page as it is drawn, for a search to go through: the segments shown, one to a
/// line, and where each of them starts in it. A match of it is shown by its offsets in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PageText {
    text: String,
    starts: Vec<usize>,
}

impl PageText {
    /// The text of `segments`, one to a line; a segment past the first lines of code shown is
    /// given as it is shown there.
    fn new(segments: &[&str]) -> PageText {
        let mut text = String::new();
        let mut starts = Vec::with_capacity(segments.len());
        for (at, segment) in segments.iter().enumerate() {
            if at > 0 {
                text.push('\n');
            }
            starts.push(text.len());
            text.push_str(segment);
        }
        PageText { text, starts }
    }

    /// The offset in the text of `place`: a place past the part of a segment shown is where that
    /// part ends.
    fn offset(&self, place: Place) -> Option<usize> {
        let start = *self.starts.get(place.segment)?;
        let end = self.end(place.segment)?;
        Some(start + place.offset.min(end - start))
    }

    /// Where in the text the part of the segment shown ends: at the line break after it, or at
    /// the end of the text.
    fn end(&self, segment: usize) -> Option<usize> {
        match self.starts.get(segment + 1) {
            Some(next) => next.checked_sub(1),
            None => self.starts.get(segment).map(|_| self.text.len()),
        }
    }

    /// The place at `offset` of the text, on the boundary of a character.
    fn place(&self, offset: usize) -> Option<Place> {
        let offset = char_boundary(&self.text, offset.min(self.text.len()));
        let segment = self.starts.partition_point(|&start| start <= offset).checked_sub(1)?;
        Some(Place { segment, offset: offset - self.starts[segment] })
    }

    /// The text of `range`, its segments on lines of their own, if it is not longer than `most`
    /// bytes: a selection of a whole page, or of one huge segment, is told to be too long before
    /// any of it is gathered.
    fn slice(&self, range: Range<usize>, most: usize) -> Option<String> {
        if range.len() > most {
            return None;
        }
        let (first, last) = (self.place(range.start)?.segment, self.place(range.end)?.segment);
        let mut text = String::new();
        for segment in first..=last {
            let start = self.starts[segment];
            let end = self.end(segment)?;
            let from = range.start.clamp(start, end) - start;
            let to = range.end.clamp(start, end) - start;
            if segment != first {
                text.push('\n');
            }
            if from < to {
                let piece = self.text.get(start + from..start + to)?;
                if text.len() + piece.len() > most {
                    return None;
                }
                text.push_str(piece);
            }
            if text.len() > most {
                return None;
            }
        }
        (!text.is_empty()).then_some(text)
    }
}

/// A diagram of the page: its source, the block it is in and its area there. The same diagram twice
/// is laid out, enlarged and found apart.
type DiagramKey = (String, usize, usize);

/// The widths of the columns of a table — least and most — and the fonts they were measured in.
struct ColumnWidths {
    size: Pixels,
    font: SharedString,
    code: SharedString,
    widths: Vec<(Pixels, Pixels)>,
}

/// Where a diagram was painted, and how far below the top of its block: it grows down from there.
#[derive(Clone, Copy)]
struct DiagramPlace {
    bounds: Bounds<Pixels>,
    below: Pixels,
}

/// A diagram, by its source and theme.
enum Diagram {
    Drawing,
    /// The image, and its size at 100%.
    Drawn(Arc<Image>, Size<f32>),
    /// What is wrong with its source.
    Failed(SharedString),
}

/// An image of the page, read from its file in the background, and when the file was changed then.
enum Picture {
    Reading,
    /// The image, its size if its kind tells it, and when its file was changed.
    Read(Arc<Image>, Option<Size<f32>>, Option<SystemTime>),
    /// Not one the page shows: not a plain file, too large, of a kind unknown, an SVG that refers to
    /// other files.
    Refused(Option<SystemTime>),
}

pub struct MarkdownPreview {
    focus: FocusHandle,
    list: ListState,
    blocks: Rc<Vec<Block>>,
    /// The first segment of each block, and the text of every segment in order: the selection is
    /// made of them.
    starts: Vec<usize>,
    segments: Vec<SharedString>,
    /// The text of the page for a search, in the order of reading; and how many times it changed,
    /// which a count of matches told of it knows by.
    page_text: PageText,
    generation: u64,
    /// The folder of the document: images with a relative path are there.
    folder: Option<PathBuf>,
    diagrams: HashMap<(String, bool), Diagram>,
    pictures: HashMap<PathBuf, Picture>,
    /// What comes before what is wrong with a diagram, in the language of the interface.
    diagram_error: SharedString,
    /// Where the selection started and where it ends now.
    selection: Option<(Place, Place)>,
    selecting: bool,
    /// Whether the preview has the keyboard in the active window: the selection shows in full color.
    focused: bool,
    /// Whether the selection shows in full color as if the preview had the focus: the find bar
    /// that looks through it is open.
    emphasized: bool,
    /// A match found to show: its segment and where it is in it, until the page is laid out at it.
    revealing: Option<Reveal>,
    /// The segments painted in the last frame, where the mouse can find them.
    layouts: Rc<RefCell<Vec<(usize, TextLayout)>>>,
    /// The areas that scroll sideways — wide tables, enlarged diagrams — by their block and their
    /// number in it; and the next of the block being laid out.
    areas: HashMap<(usize, usize), ScrollHandle>,
    area: (usize, usize),
    /// How many times each diagram is enlarged over its width on the page.
    zooms: HashMap<DiagramKey, f32>,
    /// The width the page gives each diagram, as the last frame laid it out; and where the
    /// diagrams were painted, which a press does not select text over.
    diagram_widths: Rc<RefCell<HashMap<DiagramKey, Pixels>>>,
    diagram_places: Rc<RefCell<HashMap<DiagramKey, DiagramPlace>>>,
    /// Whether a diagram was enlarged since the last frame: the list scrolls from where it was
    /// painted, which the zoom moved.
    zoomed: Rc<Cell<bool>>,
    /// Whether every block is measured, or those in view.
    measure_all: bool,
    /// The widths of the columns of the tables, by their areas: measuring them takes a while.
    table_widths: HashMap<(usize, usize), ColumnWidths>,
    /// A scroll bar being dragged.
    dragging: Option<Drag>,
    /// The direction a gesture of the trackpad started in, which it keeps to over an area.
    gesture: OngoingScroll,
    /// The link followed last, and when.
    followed: Option<(String, Instant)>,
    /// The link under the pointer: its segment, and its number in it.
    hovered_link: Option<(usize, usize)>,
    reading: Option<Task<()>>,
}

/// A scroll bar being dragged, and where its thumb was taken.
enum Drag {
    Page { grab: Pixels },
    Area { handle: ScrollHandle, grab: Pixels },
}

/// A match to show: its segment and where it is in it. The page is scrolled to its block first,
/// and once that is drawn — one frame, which `drawn` tells of — the layout of the text says
/// where in the block the match is.
struct Reveal {
    segment: usize,
    offset: usize,
    drawn: bool,
    tries: u8,
}

impl MarkdownPreview {
    /// A preview that tells what is wrong with a diagram after `diagram_error`.
    pub fn new(diagram_error: SharedString, cx: &mut Context<Self>) -> Self {
        MarkdownPreview {
            focus: cx.focus_handle(),
            list: list_state(true),
            blocks: Rc::new(Vec::new()),
            starts: Vec::new(),
            segments: Vec::new(),
            page_text: PageText::default(),
            generation: 0,
            folder: None,
            diagrams: HashMap::new(),
            pictures: HashMap::new(),
            diagram_error,
            selection: None,
            selecting: false,
            focused: false,
            emphasized: false,
            revealing: None,
            layouts: Rc::default(),
            areas: HashMap::new(),
            area: (0, 0),
            zooms: HashMap::new(),
            diagram_widths: Rc::default(),
            diagram_places: Rc::default(),
            zoomed: Rc::default(),
            measure_all: true,
            table_widths: HashMap::new(),
            dragging: None,
            gesture: OngoingScroll::default(),
            followed: None,
            hovered_link: None,
            reading: None,
        }
    }

    /// Shows the document `markdown`, whose images with a relative path are in `folder`. It is read
    /// in the background: what showed before stays until then, and where the page was scrolled.
    pub fn set_markdown(&mut self, markdown: String, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        let read = cx.background_spawn(async move {
            // What cannot be read shows nothing rather than ending the program.
            let blocks = catch_unwind(|| markdown::parse(&markdown)).unwrap_or_default();
            let mut segments = Vec::new();
            let mut shown = Vec::new();
            let starts = blocks
                .iter()
                .map(|block| {
                    let start = segments.len();
                    block_segments(block, &mut |text, clipped| {
                        segments.push(SharedString::from(text.to_owned()));
                        // Code is shown up to its first lines: the part not drawn is not searched.
                        shown.push(if clipped { shown_code(text) } else { text });
                    });
                    start
                })
                .collect::<Vec<_>>();
            let page_text = PageText::new(&shown);
            (blocks, starts, segments, page_text)
        });
        self.reading = Some(cx.spawn(async move |preview, cx| {
            let (blocks, starts, segments, page_text) = read.await;
            let _ = preview.update(cx, |preview, cx| {
                let scrolled = preview.list.logical_scroll_top();
                let same = preview.segments == segments && preview.folder == folder;
                let text_changed = preview.page_text != page_text;
                let measure_all = blocks.len() <= MEASURED_BLOCKS;
                if measure_all != preview.measure_all {
                    preview.list = list_state(measure_all);
                    preview.measure_all = measure_all;
                }
                preview.list.reset(blocks.len());
                preview.list.scroll_to(scrolled);
                preview.forget_unused(&blocks, folder.as_deref(), cx);
                preview.folder = folder;
                (preview.blocks, preview.starts, preview.segments) = (Rc::new(blocks), starts, segments);
                if text_changed {
                    preview.page_text = page_text;
                    preview.generation += 1;
                }
                if !same {
                    preview.selection = None;
                    preview.revealing = None;
                    // The areas and the diagrams are found by their blocks, which are others now.
                    preview.areas.clear();
                    preview.zooms.clear();
                    preview.diagram_widths.borrow_mut().clear();
                }
                preview.table_widths.clear();
                // What was painted was of the text before: the mouse finds nothing until the next frame.
                preview.layouts.borrow_mut().clear();
                preview.reading = None;
                cx.notify();
            });
        }));
    }

    /// The text of the page as it is drawn, for a search to go through: its segments in the order
    /// of reading, one to a line, as the page shows them. The parts of code past the first lines
    /// shown are not in it, nor is the markup, the source of a diagram or the text of an image.
    pub fn page_text(&self) -> &str {
        &self.page_text.text
    }

    /// How many times the text of the page changed: what a search told of it holds while it stays
    /// the same.
    pub fn page_generation(&self) -> u64 {
        self.generation
    }

    /// The selection in the text of the page, if there is one: where a press put it too, which a
    /// search goes on from, as the caret of the text does.
    pub fn page_selection(&self) -> Option<Range<usize>> {
        let (anchor, head) = self.selection?;
        let (start, end) = (self.page_text.offset(anchor)?, self.page_text.offset(head)?);
        Some(start.min(end)..start.max(end))
    }

    /// The selected text of the page, its segments on lines of their own, if it is not longer
    /// than `most` bytes — what Find puts in its field. Less than Copy takes: the part of a code
    /// block not shown is not in it.
    pub fn selected_page_text(&self, most: usize) -> Option<String> {
        self.page_text.slice(self.page_selection()?, most)
    }

    /// Shows the range of the text of the page: selects it, and scrolls the page so that it is in
    /// view — to the block of the match, and, once the page is laid out there, to the match in it.
    pub fn reveal(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let (Some(start), Some(end)) = (self.page_text.place(range.start), self.page_text.place(range.end)) else {
            return;
        };
        self.selection = Some((start, end));
        // Found in view already: the page stays where it is — unless a wide table hides it.
        if let Some((_, layout)) = self.layouts.borrow().iter().find(|(segment, _)| *segment == start.segment)
            && let Some(at) = layout.position_for_index(start.offset)
        {
            let viewport = self.list.viewport_bounds();
            if at.y >= viewport.top()
                && at.y + layout.line_height() <= viewport.bottom()
                && !self.area_hides(start.segment, at)
            {
                self.revealing = None;
                cx.notify();
                return;
            }
        }
        let Some(block) = self.block_of_segment(start.segment) else { return };
        self.list.scroll_to(ListOffset { item_ix: block, offset_in_item: px(0.) });
        self.revealing = Some(Reveal { segment: start.segment, offset: start.offset, drawn: false, tries: 0 });
        cx.notify();
    }

    /// Whether the selection shows in full color, as it does while the find bar is open.
    pub fn is_emphasized(&self) -> bool {
        self.emphasized
    }

    /// Shows the selection in full color while the page does not have the focus: the find bar
    /// that looks through it has.
    pub fn set_emphasized(&mut self, emphasized: bool, cx: &mut Context<Self>) {
        self.emphasized = emphasized;
        cx.notify();
    }

    /// The block that the segment `segment` belongs to: the last one that starts at or before it.
    fn block_of_segment(&self, segment: usize) -> Option<usize> {
        self.starts.partition_point(|&start| start <= segment).checked_sub(1)
    }

    /// Whether the match at `at` in the segment `segment` is hidden by a wide table that scrolls
    /// sideways: its column is past the edge of the table's view.
    fn area_hides(&self, segment: usize, at: Point<Pixels>) -> bool {
        let Some(block) = self.block_of_segment(segment) else { return false };
        self.areas.iter().any(|((of, _), handle)| {
            *of == block && {
                let bounds = handle.bounds();
                handle.max_offset().x > px(0.)
                    && at.y >= bounds.top()
                    && at.y <= bounds.bottom()
                    && (at.x < bounds.left() || at.x > bounds.right())
            }
        })
    }

    /// Scrolls sideways the area of the block of `segment` the match at `at` is in, if it is a
    /// wide table and the match is past its edge, so that the match is in view; tells whether it
    /// scrolled.
    fn scroll_area_to_match(&self, segment: usize, at: Point<Pixels>) -> bool {
        let Some(block) = self.block_of_segment(segment) else { return false };
        let margin = px(24.);
        let mut scrolled = false;
        for ((of, _), handle) in &self.areas {
            let bounds = handle.bounds();
            let max = handle.max_offset().x;
            if *of != block || max <= px(0.) || at.y < bounds.top() || at.y > bounds.bottom() {
                continue;
            }
            let delta = if at.x < bounds.left() + margin {
                at.x - (bounds.left() + margin)
            } else if at.x > bounds.right() - margin {
                at.x - (bounds.right() - margin)
            } else {
                continue;
            };
            let offset = handle.offset();
            handle.set_offset(point((offset.x - delta).clamp(-max, px(0.)), offset.y));
            scrolled = true;
        }
        scrolled
    }

    /// Scrolls the page so that the match at `offset` in the segment of `layout` is in view, a
    /// third of the page from the top — if it is not in view already; a wide table it is in scrolls
    /// sideways to it. Tells whether it scrolled an area, which the next frame shows.
    fn scroll_to_match(&mut self, layout: &TextLayout, offset: usize, segment: usize) -> bool {
        let Some(at) = layout.position_for_index(offset) else { return false };
        let scrolled = self.scroll_area_to_match(segment, at);
        let viewport = self.list.viewport_bounds();
        if at.y >= viewport.top() && at.y + layout.line_height() <= viewport.bottom() {
            return scrolled;
        }
        let Some(block) = self.block_of_segment(segment) else { return scrolled };
        let Some(item) = self.list.bounds_for_item(block) else { return scrolled };
        let inside = at.y - item.top();
        let offset_in_item = (inside - viewport.size.height / 3.).max(px(0.));
        self.list.scroll_to(ListOffset { item_ix: block, offset_in_item });
        scrolled
    }

    /// Lets go of the diagrams and images no longer in `blocks`, and reads again those whose
    /// files changed.
    fn forget_unused(&mut self, blocks: &[Block], folder: Option<&Path>, cx: &mut Context<Self>) {
        let mut sources = Vec::new();
        let mut urls = Vec::new();
        for block in blocks {
            block_resources(block, &mut sources, &mut urls);
        }
        let mut gone = Vec::new();
        self.diagrams.retain(|(source, _), diagram| {
            let keep = sources.contains(&source.as_str());
            if let (false, Diagram::Drawn(image, _)) = (keep, &diagram) {
                gone.push(image.clone());
            }
            keep
        });
        let files: Vec<PathBuf> = urls.iter().filter_map(|url| markdown::local_file(url, folder)).collect();
        let mut changed = Vec::new();
        self.pictures.retain(|path, picture| {
            let keep = files.contains(path);
            match (keep, &picture) {
                (false, Picture::Read(image, ..)) => gone.push(image.clone()),
                (true, Picture::Read(_, _, modified) | Picture::Refused(modified)) => {
                    changed.push((path.clone(), *modified));
                }
                _ => {}
            }
            keep
        });
        for image in gone {
            ImageSource::Image(image).remove_asset(cx);
        }
        // Images changed by another program show as they are now.
        for (path, modified) in changed {
            let check = cx.background_spawn({
                let path = path.clone();
                async move { std::fs::metadata(&path).ok().and_then(|metadata| metadata.modified().ok()) }
            });
            cx.spawn(async move |preview, cx| {
                if check.await != modified {
                    let _ = preview.update(cx, |preview, cx| preview.read_picture(path, cx));
                }
            })
            .detach();
        }
    }

    /// The text selected, segments on lines of their own.
    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.ordered_selection()?;
        let mut text = String::new();
        for segment in start.segment..=end.segment.min(self.segments.len().saturating_sub(1)) {
            let whole = self.segments.get(segment)?;
            let from = if segment == start.segment { start.offset } else { 0 };
            let to = if segment == end.segment { end.offset } else { whole.len() };
            if segment != start.segment {
                text.push('\n');
            }
            text.push_str(whole.get(from.min(to)..to).unwrap_or_default());
        }
        (!text.is_empty()).then_some(text)
    }

    fn ordered_selection(&self) -> Option<(Place, Place)> {
        let (anchor, head) = self.selection?;
        (anchor != head).then(|| if anchor < head { (anchor, head) } else { (head, anchor) })
    }

    /// The part of the segment `segment` drawn as `text` that is selected, on the boundaries of its
    /// characters.
    fn selected_in(&self, segment: usize, text: &str) -> Option<Range<usize>> {
        let (start, end) = self.ordered_selection()?;
        if segment < start.segment || segment > end.segment {
            return None;
        }
        let from = if segment == start.segment { start.offset } else { 0 };
        let to = if segment == end.segment { end.offset } else { text.len() };
        let (from, to) = (char_boundary(text, from), char_boundary(text, to));
        (from < to).then_some(from..to)
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(last) = self.segments.len().checked_sub(1) {
            self.selection = Some((Place::default(), Place { segment: last, offset: self.segments[last].len() }));
            cx.notify();
        }
    }

    /// Follows the link `url`: a page of the web or a letter opens in its program of the system; a
    /// file of text in a tab, another file or a folder in the file manager, as one a `file:` URL
    /// names does; an anchor goes to its heading. A link of another scheme leads nowhere: it could
    /// start any program.
    fn follow(&mut self, url: &str, cx: &mut Context<Self>) {
        // A part of the link selected by dragging over it, or by Shift and a click.
        if self.ordered_selection().is_some() {
            return;
        }
        let now = Instant::now();
        if let Some((last, at)) = &self.followed
            && last == url
            && now.duration_since(*at) < DOUBLE_CLICK
        {
            return;
        }
        self.followed = Some((url.to_owned(), now));
        let (path, open) = match markdown::link_target(url, self.folder.as_deref()) {
            Some(LinkTarget::Web(url)) => return cx.open_url(&url),
            Some(LinkTarget::Heading(anchor)) => return self.go_to_heading(&anchor, cx),
            Some(LinkTarget::File(path)) => (path, true),
            Some(LinkTarget::Reveal(path)) => (path, false),
            None => return,
        };
        // What the file is, it is asked of the disk in the background: on a share of the network,
        // or kept in the cloud, it takes a while.
        let kind = cx.background_spawn({
            let path = path.clone();
            async move { file_kind(&path) }
        });
        cx.spawn(async move |preview, cx| {
            let kind = kind.await;
            let _ = preview.update(cx, |_, cx| match kind {
                Some(FileKind::Text) if open => cx.emit(PreviewEvent::OpenFile(path)),
                Some(_) => cx.reveal_path(&path),
                None => {}
            });
        })
        .detach();
    }

    /// Scrolls the page to the heading of the anchor `anchor`, named as GitHub names them: of two
    /// headings of the same text, the second has `-1` after its name.
    fn go_to_heading(&mut self, anchor: &str, cx: &mut Context<Self>) {
        let anchor = anchor.to_lowercase();
        let mut headings = Vec::new();
        for (index, block) in self.blocks.iter().enumerate() {
            block_headings(block, index, &mut headings);
        }
        let names = markdown::slugs(headings.iter().map(|(_, text)| text.as_str()));
        if let Some(at) = names.iter().position(|name| *name == anchor) {
            // A heading in a list or a quote: the top of its block.
            self.list.scroll_to(ListOffset { item_ix: headings[at].0, offset_in_item: px(0.) });
            cx.notify();
        }
    }

    /// The place of the text under `position`, or the nearest one: the segment nearest above or
    /// below, then nearest beside — of the cells of a row of a table — and before a segment the
    /// place is above, after one it is below.
    fn place_at(&self, position: Point<Pixels>) -> Option<Place> {
        let layouts = self.layouts.borrow();
        let distance = |layout: &TextLayout| {
            let bounds = layout.bounds();
            let apart = |at: Pixels, from: Pixels, to: Pixels| f32::from((from - at).max(at - to).max(px(0.)));
            (apart(position.y, bounds.top(), bounds.bottom()), apart(position.x, bounds.left(), bounds.right()))
        };
        let (segment, layout) = layouts.iter().min_by(|(_, a), (_, b)| {
            let (a, b) = (distance(a), distance(b));
            a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
        })?;
        let bounds = layout.bounds();
        let offset = if position.y < bounds.top() {
            0
        } else if position.y > bounds.bottom() {
            layout.len()
        } else {
            layout.index_for_position(position).unwrap_or_else(|nearest| nearest)
        };
        Some(Place { segment: *segment, offset: offset.min(layout.len()) })
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        // A press on a diagram is for enlarging it, not for selecting text.
        if self.diagram_places.borrow().values().any(|place| place.bounds.contains(&event.position)) {
            return;
        }
        let place = self.place_at(event.position);
        self.selection = match (event.modifiers.shift, self.selection, place) {
            (true, Some((anchor, _)), Some(place)) => Some((anchor, place)),
            (_, _, Some(place)) => Some((place, place)),
            _ => None,
        };
        self.selecting = place.is_some();
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.dragging.is_some() {
            if event.pressed_button == Some(MouseButton::Left) {
                self.drag_to(event.position, cx);
            } else {
                self.end_drag();
            }
            return;
        }
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            return;
        }
        if let (Some((anchor, _)), Some(place)) = (self.selection, self.place_at(event.position)) {
            self.selection = Some((anchor, place));
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
        self.end_drag();
    }

    fn end_drag(&mut self) {
        if let Some(Drag::Page { .. }) = self.dragging.take() {
            self.list.scrollbar_drag_ended();
        }
    }

    /// A press on the scroll bar of the page: on the thumb it takes it, elsewhere the thumb comes
    /// there.
    fn page_bar_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let viewport = self.list.viewport_bounds();
        let Some((top, height)) = page_thumb(&self.list, viewport.size.height) else { return };
        let y = event.position.y - viewport.top();
        let grab = if y >= top && y <= top + height { y - top } else { height / 2. };
        self.list.scrollbar_drag_started();
        self.dragging = Some(Drag::Page { grab });
        self.drag_to(event.position, cx);
    }

    /// A press on the scroll bar of an area, as on that of the page.
    fn area_bar_down(&mut self, handle: &ScrollHandle, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let viewport = handle.bounds();
        let Some((left, width)) = area_thumb(handle, viewport.size.width) else { return };
        cx.stop_propagation();
        let x = event.position.x - viewport.left();
        let grab = if x >= left && x <= left + width { x - left } else { width / 2. };
        self.dragging = Some(Drag::Area { handle: handle.clone(), grab });
        self.drag_to(event.position, cx);
    }

    /// The thumb being dragged goes to `position`, and what it scrolls with it.
    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let fraction =
            |at: Pixels, free: Pixels| if free > px(0.) { (f32::from(at) / f32::from(free)).clamp(0., 1.) } else { 0. };
        match &self.dragging {
            Some(Drag::Page { grab }) => {
                let viewport = self.list.viewport_bounds();
                let Some((_, height)) = page_thumb(&self.list, viewport.size.height) else { return };
                let max = self.list.max_offset_for_scrollbar().y;
                let part = fraction(position.y - viewport.top() - *grab, viewport.size.height - height);
                self.list.set_offset_from_scrollbar(point(px(0.), -(max * part)));
            }
            Some(Drag::Area { handle, grab }) => {
                let viewport = handle.bounds();
                let Some((_, width)) = area_thumb(handle, viewport.size.width) else { return };
                let max = handle.max_offset().x;
                let part = fraction(position.x - viewport.left() - *grab, viewport.size.width - width);
                handle.set_offset(point(-(max * part), handle.offset().y));
            }
            None => return,
        }
        cx.notify();
    }

    /// The diagram `key`, of the size `natural` at 100%, `zoom` times as wide as the page gives it
    /// — not narrower — the point under `position` staying where it is.
    fn zoom(
        &mut self,
        key: &DiagramKey,
        natural: Size<f32>,
        zoom: f32,
        position: Point<Pixels>,
        handle: &ScrollHandle,
        cx: &mut Context<Self>,
    ) {
        let block = key.1;
        let old = self.zooms.get(key).copied().unwrap_or(1.);
        let new = zoom.clamp(1., MAX_ZOOM);
        let given = self.diagram_widths.borrow().get(key).copied();
        let place = self.diagram_places.borrow().get(key).copied();
        let (Some(given), Some(place)) = (given, place) else { return };
        if (new - old).abs() < 0.001 || natural.width <= 0. || given <= px(0.) {
            return;
        }
        if new > 1. {
            self.zooms.insert(key.clone(), new);
        } else {
            self.zooms.remove(key);
        }
        self.zoomed.set(true);
        let fit = px(natural.width).min(given);
        let (before, after) = (fit * old, fit * new);
        // Sideways the point under the pointer stays; a diagram that fits is centred.
        let viewport = handle.bounds();
        let left = if before <= given { (given - before) / 2. } else { handle.offset().x };
        let x = position.x - viewport.left();
        let across = ((x - left) / before).clamp(0., 1.);
        let offset = if after <= given { px(0.) } else { (x - after * across).clamp(given - after, px(0.)) };
        handle.set_offset(point(offset, px(0.)));
        // The diagram grows down from its top: the page scrolls by what grows above the point.
        // Where the block is now comes from the list, which knows how far it was scrolled since
        // the last frame; the heights it has of the blocks above it are right.
        let height = natural.height / natural.width;
        let top = self.list.bounds_for_item(block).map_or(place.bounds.top(), |item| item.top() + place.below);
        let down = ((position.y - top) / (before * height)).clamp(0., 1.);
        let block_top = position.y - after * height * down - place.below;
        let page_top = self.list.viewport_bounds().top();
        if block_top <= page_top {
            // The block is as high as it is now: the list does not know it yet.
            self.list.scroll_to(ListOffset { item_ix: block, offset_in_item: page_top - block_top });
        } else {
            self.list.scroll_to(ListOffset { item_ix: block, offset_in_item: px(0.) });
            self.list.scroll_by(page_top - block_top);
        }
        cx.notify();
    }

    /// The wheel over an area that scrolls sideways: sideways it scrolls the area and not the page;
    /// up and down, the page. A gesture of the trackpad keeps to the direction it started in, and
    /// Shift turns the wheel of a mouse sideways.
    fn area_wheel(&mut self, handle: &ScrollHandle, event: &ScrollWheelEvent, window: &Window, cx: &mut Context<Self>) {
        // Enlarging a diagram.
        if zooming(event) {
            return;
        }
        let mut delta = event.delta.pixel_delta(window.line_height());
        if event.delta.precise() {
            self.gesture.filter(&mut delta, event.touch_phase);
        } else if delta.x.is_zero() && event.modifiers.shift {
            delta = point(delta.y, px(0.));
        }
        let max = handle.max_offset().x;
        if delta.x.is_zero() || max <= px(0.) {
            return;
        }
        let offset = handle.offset();
        handle.set_offset(point((offset.x + delta.x).clamp(-max, px(0.)), offset.y));
        cx.notify();
        if delta.y.is_zero() {
            cx.stop_propagation();
        }
    }

    /// `content` in an area that scrolls sideways when it is wider than the page, with a scroll bar
    /// then, its thumb over the bottom edge; centred if `center`.
    fn area(&mut self, content: AnyElement, center: bool, cx: &mut Context<Self>) -> (AnyElement, ScrollHandle) {
        let theme = theme(cx);
        let key = self.area;
        self.area.1 += 1;
        let handle = self.areas.entry(key).or_default().clone();
        // Wider than the page in the last frame: room for the bar under it.
        let wide = handle.max_offset().x > px(0.);
        let (painted, thumb_color) = (handle.clone(), theme.editor.thumb);
        let thumb = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                // Wider than the page or no longer: the room for the bar comes, or goes, at once.
                if (painted.max_offset().x > px(0.)) != wide {
                    window.request_animation_frame();
                }
                if let Some((left, width)) = area_thumb(&painted, bounds.size.width) {
                    let thumb = Bounds::new(point(bounds.left() + left, bounds.top() + px(2.)), size(width, px(6.)));
                    window.paint_quad(fill(thumb, rgb(thumb_color)).corner_radii(px(3.)));
                }
            },
        )
        .size_full();
        let (pressed, wheeled) = (handle.clone(), handle.clone());
        let id = key.0 * 1024 + key.1;
        let element = div()
            .relative()
            .w_full()
            .child(
                div()
                    .id(("area", id))
                    .w_full()
                    .flex()
                    .when(center, |area| area.justify_center())
                    .when(wide, |area| area.pb(px(AREA_BAR + 2.)))
                    // Scrolled by the wheel here, not as GPUI scrolls: it turns the wheel up and
                    // down sideways, and the page scrolls with the area.
                    .overflow_hidden()
                    .track_scroll(&handle)
                    .on_scroll_wheel(cx.listener(move |preview, event: &ScrollWheelEvent, window, cx| {
                        preview.area_wheel(&wheeled, event, window, cx)
                    }))
                    .child(content),
            )
            .child(
                div().id(("area-bar", id)).absolute().left_0().right_0().bottom_0().h(px(AREA_BAR)).child(thumb).when(
                    wide,
                    |bar| {
                        bar.on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |preview, event, _, cx| preview.area_bar_down(&pressed, event, cx)),
                        )
                    },
                ),
            )
            .into_any_element();
        (element, handle)
    }

    fn block_at(&mut self, index: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        self.area = (index, 0);
        let blocks = self.blocks.clone();
        let Some(block) = blocks.get(index) else { return div().into_any_element() };
        let mut segment = self.starts.get(index).copied().unwrap_or_default();
        let content = self.block(block, 0, &mut segment, window, cx);
        let last = index + 1 == blocks.len();
        // The page is as wide as the window, its margins aside; the scroll bar is in the right one.
        div()
            .w_full()
            .pl(px(32.))
            .pr(px(32. + BAR))
            .when(index == 0, |page| page.pt(px(24.)))
            .pb(px(if last { 48. } else { 14. }))
            .child(content)
            .into_any_element()
    }

    /// The element of `block`, `depth` lists deep; `segment` is its first segment, and after it the
    /// first of the next block. Nested blocks take the whole width given them: laid out to the
    /// width of their content, each level would lay out those below it twice.
    fn block(
        &mut self,
        block: &Block,
        depth: usize,
        segment: &mut usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx);
        let size = text_size(cx);
        match block {
            Block::Heading { level, content } => {
                let scale = match level {
                    1 => 2.0,
                    2 => 1.5,
                    3 => 1.25,
                    4 => 1.0,
                    5 => 0.875,
                    _ => 0.85,
                };
                div()
                    .w_full()
                    .text_size(size * scale)
                    .line_height(relative(1.25))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(*level <= 2, |heading| heading.pb(px(6.)).border_b_1().border_color(rgb(theme.border)))
                    .when(*level == 6, |heading| heading.text_color(rgb(theme.text_muted)))
                    .pt(px(if *level <= 2 { 10. } else { 6. }))
                    .child(self.inlines(content, segment, cx))
                    .into_any_element()
            }
            Block::Paragraph(content) => self.inlines(content, segment, cx),
            Block::Code { code, .. } => self.code_block(code, None, Some(segment), cx),
            Block::Html(html) => self.code_block(html, None, Some(segment), cx),
            Block::Mermaid(source) => self.diagram(source, cx),
            Block::Quote(blocks) => {
                let blocks: Vec<AnyElement> =
                    blocks.iter().map(|block| self.block(block, depth, segment, window, cx)).collect();
                div()
                    .w_full()
                    .border_l(px(3.))
                    .border_color(rgb(theme.border))
                    .pl(px(14.))
                    .text_color(rgb(theme.text_muted))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .children(blocks)
                    .into_any_element()
            }
            Block::List { start, items } => {
                let items: Vec<AnyElement> = items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| self.item(item, start.map(|start| start + i as u64), depth, segment, window, cx))
                    .collect();
                div().w_full().flex().flex_col().gap(px(4.)).children(items).into_any_element()
            }
            Block::Table { columns, header, rows } => self.table(columns, header, rows, segment, window, cx),
            Block::Rule => div().my(px(6.)).h(px(2.)).w_full().bg(rgb(theme.border)).into_any_element(),
        }
    }

    fn item(
        &mut self,
        item: &Item,
        number: Option<u64>,
        depth: usize,
        segment: &mut usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let marker = match (item.checked, number) {
            (Some(true), _) => "☑".to_owned(),
            (Some(false), _) => "☐".to_owned(),
            (None, Some(number)) => format!("{number}."),
            (None, None) => ["•", "◦", "▪"][depth % 3].to_owned(),
        };
        let blocks: Vec<AnyElement> =
            item.blocks.iter().map(|block| self.block(block, depth + 1, segment, window, cx)).collect();
        div()
            .w_full()
            .flex()
            .gap(px(6.))
            .child(div().flex_none().w(px(22.)).flex().justify_end().child(marker))
            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(4.)).children(blocks))
            .into_any_element()
    }

    /// A table as tables of the web are laid out: each column as wide as its text on one line if
    /// the page has room, else no narrower than its widest word, the room there is shared by the
    /// columns that need it; narrower than its words, the table scrolls sideways. The text is
    /// measured here, as GPUI knows no least width of text that wraps: every cell of a column
    /// has the same least, most and share of the room, which keeps the columns straight.
    fn table(
        &mut self,
        columns: &[Align],
        header: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
        segment: &mut usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx);
        let count = columns.len().max(1);
        let all_rows = || std::iter::once((header, true)).chain(rows.iter().map(|row| (row.as_slice(), false)));
        let style = window.text_style();
        let size = style.font_size.to_pixels(window.rem_size());
        let code = monospace(cx);
        // Measured once for the text as it is, in these fonts: the table is laid out every frame.
        let key = self.area;
        let measured = self.table_widths.get(&key).filter(|measured| {
            measured.size == size
                && measured.font == style.font_family
                && measured.code == code
                && measured.widths.len() == count
        });
        let widths = match measured {
            Some(measured) => measured.widths.clone(),
            None => {
                let mut widths = vec![(px(0.), px(0.)); count];
                for (row, is_header) in all_rows() {
                    let weight = if is_header { FontWeight::SEMIBOLD } else { style.font_weight };
                    let font = Font { weight, ..style.font() };
                    for (width, cell) in widths.iter_mut().zip(row) {
                        let (least, most) = self.cell_widths(cell, &font, &code, size, window);
                        *width = (width.0.max(least), width.1.max(most));
                    }
                }
                // The padding and the border of a cell, and a pixel for rounding.
                let room = px(2. * CELL_PADDING + 2.);
                let widths: Vec<(Pixels, Pixels)> = widths
                    .into_iter()
                    .map(|(least, most)| (least.ceil() + room, most.max(least).ceil() + room))
                    .collect();
                let measured = ColumnWidths { size, font: style.font_family.clone(), code, widths: widths.clone() };
                self.table_widths.insert(key, measured);
                widths
            }
        };
        let mut lines = Vec::with_capacity(rows.len() + 1);
        for (row, is_header) in all_rows() {
            let mut cells = Vec::with_capacity(count);
            for (column, &(least, most)) in widths.iter().enumerate() {
                let content = row.get(column).map(|content| self.inlines(content, segment, cx));
                let cell = div()
                    .flex_basis(least)
                    // The room is shared alike, which a column of short text has all it needs of
                    // first: it stays on its lines, and the long text of the others wraps.
                    .flex_grow(if most > least { 1. } else { 0. })
                    .flex_shrink_0()
                    .min_w(least)
                    .max_w(most)
                    .px(px(CELL_PADDING))
                    .py(px(6.))
                    .border_r_1()
                    .border_color(rgb(theme.border))
                    // The text goes to its place, rather than its lines in its box: GPUI finds the
                    // characters under the mouse as if lines were to the left. It wraps at the
                    // width of the cell.
                    .flex()
                    .map(|cell| match columns.get(column) {
                        Some(Align::Center) => cell.justify_center(),
                        Some(Align::Right) => cell.justify_end(),
                        _ => cell,
                    })
                    .children(content.map(|content| div().min_w_0().child(content)));
                cells.push(cell);
            }
            let line = div()
                .flex()
                .w_full()
                .border_b_1()
                .border_color(rgb(theme.border))
                .when(is_header, |line| line.font_weight(FontWeight::SEMIBOLD).bg(rgb(theme.bar)))
                .children(cells);
            lines.push(line);
        }
        let (least, most) = widths.iter().fold((px(1.), px(1.)), |sum, width| (sum.0 + width.0, sum.1 + width.1));
        let table = div()
            .flex_none()
            .w(most)
            .max_w_full()
            .min_w(least)
            .border_t_1()
            .border_l_1()
            .border_color(rgb(theme.border))
            .children(lines)
            .into_any_element();
        self.area(table, false, cx).0
    }

    /// The least width the cell `content` takes — its widest word, which does not break; an image
    /// shrinks, but not much — and the most: its lines unwrapped, an image as large as it is. Text
    /// is in `font`, code in `code`, at `size`.
    fn cell_widths(
        &self,
        content: &[Inline],
        font: &Font,
        code: &SharedString,
        size: Pixels,
        window: &Window,
    ) -> (Pixels, Pixels) {
        let (mut least, mut most) = (px(0.), px(0.));
        for inline in content {
            let shown;
            let (text, styled) = match inline {
                Inline::Text(text) => (text.text.as_str(), Some(text)),
                Inline::Image { url, alt, .. } => {
                    let path = markdown::local_file(url, self.folder.as_deref());
                    if let Some(Picture::Read(_, natural, _)) = path.and_then(|path| self.pictures.get(&path)) {
                        let width = natural.map_or(px(PICTURE_UNKNOWN), |natural| px(natural.width));
                        least = least.max(width.min(px(PICTURE_LEAST)));
                        most = most.max(width);
                        continue;
                    }
                    // Its text, as the page shows an image it does not draw.
                    shown = format!("[{}]", if alt.is_empty() { url } else { alt });
                    (shown.as_str(), None)
                }
            };
            let mut start = 0;
            for line in text.split('\n') {
                let range = start..start + line.len();
                start = range.end + 1;
                if line.is_empty() {
                    continue;
                }
                let runs = match styled {
                    Some(styled) => text_runs(styled, range, font, code),
                    None => vec![text_run(line.len(), font.clone())],
                };
                let shaped = window.text_system().shape_line(SharedString::from(line.to_owned()), size, &runs, None);
                most = most.max(shaped.width);
                least = least.max(widest_word(line, &shaped));
            }
        }
        (least, most)
    }

    /// Text with images among it: the images on lines of their own.
    fn inlines(&mut self, content: &[Inline], segment: &mut usize, cx: &mut Context<Self>) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::with_capacity(content.len());
        for inline in content {
            match inline {
                Inline::Text(text) => {
                    children.push(self.text(text, Some(*segment), cx));
                    *segment += 1;
                }
                Inline::Image { url, alt, link } => children.push(self.image(url, alt, link.as_deref(), cx)),
            }
        }
        match children.len() {
            1 => children.pop().unwrap_or_else(|| div().into_any_element()),
            _ => div().w_full().flex().flex_col().gap(px(4.)).children(children).into_any_element(),
        }
    }

    /// Text with its styles; a segment, if `segment` is its number, with the part of the selection
    /// in it, which the mouse can find once it is painted.
    fn text(&self, text: &Text, segment: Option<usize>, cx: &Context<Self>) -> AnyElement {
        let theme = theme(cx);
        let selected = segment.and_then(|segment| self.selected_in(segment, &text.text));
        let selection =
            if self.focused || self.emphasized { theme.editor.selection } else { theme.editor.selection_inactive };
        let mut highlights = Vec::with_capacity(text.runs.len() + 2);
        let mut fonts = Vec::new();
        for run in &text.runs {
            for (range, in_selection) in split(run.range.clone(), selected.clone()) {
                let mut highlight = highlight(run.style, theme);
                if in_selection {
                    highlight.background_color = Some(color(selection));
                }
                if run.style.code {
                    fonts.push((range.clone(), monospace(cx)));
                }
                highlights.push((range, highlight));
            }
        }
        let styled = StyledText::new(SharedString::from(text.text.clone()))
            .with_highlights(highlights)
            .with_font_family_overrides(fonts);
        let Some(segment) = segment else { return styled.into_any_element() };
        // Painted, the layout knows where its text is: the bounds come with prepainting, which is
        // done for every element before any paints.
        let (layouts, layout) = (self.layouts.clone(), styled.layout().clone());
        let found = canvas(|_, _, _| {}, move |_, _, _, _| layouts.borrow_mut().push((segment, layout)));
        let styled = if text.links.is_empty() {
            styled.into_any_element()
        } else {
            // Its links are clicked; the pointer over them is a hand, and a tooltip tells where
            // they lead.
            let ranges: Vec<Range<usize>> = text.links.iter().map(|link| link.range.clone()).collect();
            let urls: Rc<[String]> = text.links.iter().map(|link| link.url.clone()).collect();
            let (told, within, hovering) = (urls.clone(), ranges.clone(), ranges.clone());
            let (preview, hovered) = (cx.weak_entity(), cx.weak_entity());
            // A tooltip shown stays while the pointer is over the text: over another of its links,
            // the text is another element, with a tooltip of its own.
            let link = self.hovered_link.filter(|(of, _)| *of == segment).map(|(_, link)| link);
            let id = SharedString::from(format!("links {segment} {link:?}"));
            InteractiveText::new(id, styled)
                .on_click(ranges, move |index, _, cx| {
                    if let Some(url) = urls.get(index) {
                        let _ = preview.update(cx, |preview, cx| preview.follow(url, cx));
                    }
                })
                .on_hover(move |at, _, _, cx| {
                    let link = at.and_then(|at| hovering.iter().position(|range| range.contains(&at)));
                    let _ = hovered.update(cx, |preview, cx| {
                        let now = link.map(|link| (segment, link));
                        let was = preview.hovered_link.filter(|(of, _)| *of == segment);
                        if now != was && (now.is_some() || was.is_some()) {
                            preview.hovered_link = now;
                            cx.notify();
                        }
                    });
                })
                .tooltip(move |at, window, cx| {
                    let index = within.iter().position(|range| range.contains(&at))?;
                    Some(Tooltip::builder(shorten(&told[index]), None)(window, cx))
                })
                .into_any_element()
        };
        div().relative().child(styled).child(found.absolute().size_0()).into_any_element()
    }

    /// Code on a background of its own — the first lines of a long one — with what is wrong with
    /// it if `error` tells; its text a segment if `segment` is its number, and then the next.
    fn code_block(
        &self,
        code: &str,
        error: Option<&str>,
        segment: Option<&mut usize>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx);
        let code = code.strip_suffix('\n').unwrap_or(code);
        let shown = shown_code(code);
        let text = self.text(&plain(shown), segment.as_deref().copied(), cx);
        if let Some(segment) = segment {
            *segment += 1;
        }
        div()
            .w_full()
            .p(px(12.))
            .rounded(px(6.))
            .bg(rgb(theme.editor.gutter))
            .font_family(monospace(cx))
            .text_size(text_size(cx) * 0.9)
            .line_height(relative(1.45))
            .child(text)
            .when(shown.len() < code.len(), |block| block.child(div().text_color(rgb(theme.text_muted)).child("…")))
            .when_some(error, |block, error| {
                block.child(div().pt(px(8.)).text_color(rgb(theme.error_edge)).child(error.to_owned()))
            })
            .into_any_element()
    }

    /// An image from a file, read in the background the first time it shows; one from anywhere
    /// else, or not an image the page shows, shows as its text.
    fn image(&mut self, url: &str, alt: &str, link: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx);
        let alt = SharedString::from(if alt.is_empty() { url.to_owned() } else { alt.to_owned() });
        let missing = move || div().text_color(rgb(theme.text_muted)).child(format!("[{alt}]")).into_any_element();
        let image = match markdown::local_file(url, self.folder.as_deref()) {
            None => missing(),
            Some(path) => match self.pictures.get(&path) {
                Some(Picture::Read(image, ..)) => {
                    img(image.clone()).max_w_full().with_fallback(missing).into_any_element()
                }
                Some(Picture::Refused(_)) => missing(),
                Some(Picture::Reading) => div().into_any_element(),
                None => {
                    self.read_picture(path, cx);
                    div().into_any_element()
                }
            },
        };
        // In a link, as a badge is, it follows it.
        let Some(link) = link else { return image };
        let (preview, followed) = (cx.weak_entity(), link.to_owned());
        div()
            .id(SharedString::from(format!("{url}\n{link}")))
            .cursor_pointer()
            .tooltip(Tooltip::builder(shorten(link), None))
            .on_click(move |_, _, cx| {
                let _ = preview.update(cx, |preview, cx| preview.follow(&followed, cx));
            })
            .child(image)
            .into_any_element()
    }

    /// Reads the image of the file `path` in the background.
    fn read_picture(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if let Some(Picture::Read(image, ..)) = self.pictures.insert(path.clone(), Picture::Reading) {
            ImageSource::Image(image).remove_asset(cx);
        }
        let read = cx.background_spawn({
            let path = path.clone();
            async move { read_picture(&path) }
        });
        cx.spawn(async move |preview, cx| {
            let picture = read.await;
            let _ = preview.update(cx, |preview, cx| {
                // Unless the document has no such image any more.
                if let Some(reading) = preview.pictures.get_mut(&path) {
                    *reading = picture;
                    // A table with it in a cell is as wide as the image now.
                    preview.table_widths.clear();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// A Mermaid diagram, drawn in the background the first time it shows in a theme; until then a
    /// place for it, and its source with what is wrong if it cannot be drawn.
    fn diagram(&mut self, source: &str, cx: &mut Context<Self>) -> AnyElement {
        let dark = theme(cx).appearance == Appearance::Dark;
        let key = (source.to_owned(), dark);
        if let Some(Diagram::Drawn(image, natural)) = self.diagrams.get(&key) {
            let (image, natural) = (image.clone(), *natural);
            return self.zoomable(source, image, natural, cx);
        }
        // Its area is kept for it while it is not drawn: the areas after it keep their numbers, and
        // what is kept by them — where they were scrolled, the widths of the columns of a table.
        self.area.1 += 1;
        match self.diagrams.get(&key) {
            Some(Diagram::Drawn(..)) => {}
            Some(Diagram::Failed(error)) => {
                let error = format!("{} {error}", self.diagram_error);
                return self.code_block(source, Some(&error), None, cx);
            }
            Some(Diagram::Drawing) => {}
            None => {
                self.diagrams.insert(key.clone(), Diagram::Drawing);
                let source = source.to_owned();
                // A diagram that cannot be drawn says so rather than ending the program.
                let draw = cx.background_spawn(async move {
                    catch_unwind(AssertUnwindSafe(|| mermaid::render(&source, dark)))
                        .unwrap_or_else(|_| Err("merman stopped".to_owned()))
                });
                cx.spawn(async move |preview, cx| {
                    let diagram = match draw.await {
                        Ok(svg) => Diagram::Drawn(
                            Arc::new(Image::from_bytes(ImageFormat::Svg, svg.text.into_bytes())),
                            size(svg.width, svg.height),
                        ),
                        Err(error) => Diagram::Failed(error.into()),
                    };
                    let _ = preview.update(cx, |preview, cx| {
                        // Unless the document has no such diagram any more.
                        if let Some(drawing) = preview.diagrams.get_mut(&key) {
                            *drawing = diagram;
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        div().h(px(80.)).w_full().into_any_element()
    }

    /// A drawn diagram: as wide as the page, or less if it is smaller, enlarged by a pinch or by
    /// the wheel with Cmd — Ctrl on Windows and Linux — and back by a double click; enlarged past
    /// the page it scrolls sideways.
    fn zoomable(&mut self, source: &str, image: Arc<Image>, natural: Size<f32>, cx: &mut Context<Self>) -> AnyElement {
        let (block, id) = (self.area.0, self.area.0 * 1024 + self.area.1);
        let key: DiagramKey = (source.to_owned(), block, self.area.1);
        let zoom = self.zooms.get(&key).copied().unwrap_or(1.);
        let given = self.diagram_widths.borrow().get(&key).copied();
        // Laid out once, the width the page gives is known; the first time, the image just fits.
        let shown = given.map(|given| px(natural.width).min(given) * zoom);
        let picture = match shown {
            Some(shown) => img(image).w(shown).flex_none().into_any_element(),
            None => img(image).max_w_full().into_any_element(),
        };
        let fits = match (shown, given) {
            (Some(shown), Some(given)) => shown <= given + px(0.5),
            _ => true,
        };
        let (widths, places, measured) = (self.diagram_widths.clone(), self.diagram_places.clone(), key.clone());
        let list = self.list.clone();
        let measure = canvas(
            move |area, window, _| {
                let width = area.size.width;
                if widths.borrow_mut().insert(measured.clone(), width) != Some(width) {
                    // The width changed: the image takes the new one in the next frame, which
                    // nothing else may ask for.
                    window.request_animation_frame();
                }
                (measured, area)
            },
            move |_, (measured, area), _, _| {
                let below = list.bounds_for_item(block).map_or(px(0.), |item| area.top() - item.top());
                places.borrow_mut().insert(measured, DiagramPlace { bounds: area, below });
            },
        )
        // Over the diagram: with no place given, it would be below it, where the flow puts it.
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let (area, handle) = self.area(picture, fits, cx);
        let (wheel, pinch, click) = (handle.clone(), handle.clone(), handle);
        let (wheel_key, pinch_key, click_key) = (key.clone(), key.clone(), key);
        div()
            .id(("diagram", id))
            .relative()
            .w_full()
            .child(area)
            .child(measure)
            .on_scroll_wheel(cx.listener(move |preview, event: &ScrollWheelEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(20.));
                if zooming(event) {
                    let zoom =
                        preview.zooms.get(&wheel_key).copied().unwrap_or(1.) * (f32::from(delta.y) * 0.005).exp();
                    preview.zoom(&wheel_key, natural, zoom, event.position, &wheel, cx);
                    cx.stop_propagation();
                } else if preview.zoomed.get() {
                    // The list would scroll from where it was painted, as if the zoom had not
                    // moved the page.
                    preview.list.scroll_by(-delta.y);
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .on_pinch(cx.listener(move |preview, event: &PinchEvent, _, cx| {
                let zoom = preview.zooms.get(&pinch_key).copied().unwrap_or(1.) * (1. + event.delta);
                preview.zoom(&pinch_key, natural, zoom, event.position, &pinch, cx);
                cx.stop_propagation();
            }))
            .on_click(cx.listener(move |preview, event: &ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    preview.zoom(&click_key, natural, 1., event.position(), &click, cx);
                }
            }))
            .into_any_element()
    }
}

impl EventEmitter<PreviewEvent> for MarkdownPreview {}

impl Focusable for MarkdownPreview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for MarkdownPreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.focused = self.focus.contains_focused(window, cx) && window.is_window_active();
        // A match found: the page was scrolled to its block, and once that is laid out, where the
        // match is in it is known — a frame after the scrolling, when the layouts are of it.
        if let Some(reveal) = &mut self.revealing {
            if !reveal.drawn {
                reveal.drawn = true;
                window.request_animation_frame();
            } else {
                let laid = self
                    .layouts
                    .borrow()
                    .iter()
                    .find(|(segment, _)| *segment == reveal.segment)
                    .map(|(_, layout)| layout.clone());
                match laid {
                    Some(layout) => {
                        let (offset, segment) = (reveal.offset, reveal.segment);
                        self.revealing = None;
                        // A table scrolled sideways shows the match in the next frame.
                        if self.scroll_to_match(&layout, offset, segment) {
                            window.request_animation_frame();
                        }
                    }
                    None if reveal.tries < 5 => {
                        reveal.tries += 1;
                        window.request_animation_frame();
                    }
                    None => self.revealing = None,
                }
            }
        }
        let theme = theme(cx);
        // Painted before the blocks: the segments and diagrams of the last frame go, those painted now
        // come.
        let (layouts, diagrams, zoomed) = (self.layouts.clone(), self.diagram_places.clone(), self.zoomed.clone());
        let forget = canvas(
            |_, _, _| {},
            move |_, _, _, _| {
                layouts.borrow_mut().clear();
                diagrams.borrow_mut().clear();
                zoomed.set(false);
            },
        )
        .absolute()
        .size_0();
        // The scroll bar of the page, as the editor has it, painted as the list is laid out now.
        let (painted, track, thumb) = (self.list.clone(), theme.editor.track, theme.editor.thumb);
        let bar = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                if let Some((top, height)) = page_thumb(&painted, bounds.size.height) {
                    window.paint_quad(fill(bounds, rgb(track)));
                    let thumb_bounds =
                        Bounds::new(point(bounds.left() + px(2.), bounds.top() + top), size(px(BAR - 4.), height));
                    window.paint_quad(fill(thumb_bounds, rgb(thumb)));
                }
            },
        )
        .size_full();
        let scrolls = self.list.max_offset_for_scrollbar().y > px(0.);
        div()
            .id("markdown-preview")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::select_all))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .relative()
            .size_full()
            .bg(rgb(theme.editor.background))
            .text_color(rgb(theme.editor.text))
            .text_size(text_size(cx))
            .line_height(relative(1.5))
            .child(forget)
            .child(
                list(self.list.clone(), cx.processor(|preview, index, window, cx| preview.block_at(index, window, cx)))
                    .size_full(),
            )
            .child(
                div()
                    .id("page-bar")
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(BAR))
                    .child(bar)
                    .when(scrolls, |bar| bar.on_mouse_down(MouseButton::Left, cx.listener(Self::page_bar_down))),
            )
    }
}

/// The widest word of `line`, as `shaped`: a line breaks before a word after a space, the space
/// staying with the word before, and around the characters of Chinese, Japanese and Korean. A
/// word is as wide as its glyphs, in whatever order they are laid: right to left, the first glyph
/// is of the end of the text.
fn widest_word(line: &str, shaped: &ShapedLine) -> Pixels {
    let mut breaks = Vec::new();
    let mut previous = '\0';
    for (at, c) in line.char_indices() {
        if at > 0 && ((previous == ' ' && c != ' ') || wide(c) || wide(previous)) {
            breaks.push(at);
        }
        previous = c;
    }
    let glyphs: Vec<(usize, Pixels)> =
        shaped.runs.iter().flat_map(|run| &run.glyphs).map(|glyph| (glyph.index, glyph.position.x)).collect();
    let mut words = vec![px(0.); breaks.len() + 1];
    for (i, &(index, x)) in glyphs.iter().enumerate() {
        let next = glyphs.get(i + 1).map_or(shaped.width, |&(_, x)| x);
        words[breaks.partition_point(|&at| at <= index)] += (next - x).max(px(0.));
    }
    words.into_iter().fold(px(0.), Pixels::max)
}

/// The runs of the part `range` of `text`: in `font`, bold, italic or code as its styles say.
fn text_runs(text: &Text, range: Range<usize>, font: &Font, code: &SharedString) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut at = range.start;
    for run in &text.runs {
        let (from, to) = (run.range.start.max(at), run.range.end.min(range.end));
        if from >= to {
            continue;
        }
        if from > at {
            runs.push(text_run(from - at, font.clone()));
        }
        let mut styled = font.clone();
        if run.style.strong {
            styled.weight = FontWeight::BOLD;
        }
        if run.style.emphasis {
            styled.style = FontStyle::Italic;
        }
        if run.style.code {
            styled.family = code.clone();
        }
        runs.push(text_run(to - from, styled));
        at = to;
    }
    if range.end > at {
        runs.push(text_run(range.end - at, font.clone()));
    }
    runs
}

fn text_run(len: usize, font: Font) -> TextRun {
    TextRun { len, font, color: Hsla::default(), background_color: None, underline: None, strikethrough: None }
}

/// Whether `c` is of the scripts that break between any two characters: Chinese, Japanese, Korean.
fn wide(c: char) -> bool {
    matches!(c,
        '\u{1100}'..='\u{11FF}' | '\u{2E80}'..='\u{A4CF}' | '\u{AC00}'..='\u{D7AF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FE30}'..='\u{FE4F}' | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFD}')
}

/// What a file a link leads to is.
enum FileKind {
    /// A plain file of text, which opens in a tab.
    Text,
    /// A file of another kind, or a folder, which the file manager shows.
    Other,
}

/// What the file `path` is: of text if it is a plain file none of whose first bytes is zero, as in
/// files of other kinds — unless it starts as text in UTF-16 does — and if it is not larger than a
/// file MigPad opens at once; none if it is not a file nor a folder. A pipe or a device is not
/// opened, which would wait for a writer or read forever; and the file manager of Linux opens what
/// it shows.
fn file_kind(path: &Path) -> Option<FileKind> {
    const MOST_TEXT: u64 = 64 << 20;
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.is_dir() {
        return Some(FileKind::Other);
    }
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() > MOST_TEXT {
        return Some(FileKind::Other);
    }
    let mut head = Vec::with_capacity(8192);
    std::fs::File::open(path).ok()?.take(8192).read_to_end(&mut head).ok()?;
    let text = head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) || !head.contains(&0);
    Some(if text { FileKind::Text } else { FileKind::Other })
}

/// `url` for a tooltip: no longer than a line.
fn shorten(url: &str) -> String {
    const MOST: usize = 120;
    match url.char_indices().nth(MOST) {
        Some((at, _)) => format!("{}…", &url[..at]),
        None => url.to_owned(),
    }
}

/// Whether the wheel enlarges a diagram: with Cmd on macOS, Ctrl on Windows and Linux.
fn zooming(event: &ScrollWheelEvent) -> bool {
    if cfg!(target_os = "macos") { event.modifiers.platform } else { event.modifiers.control }
}

/// The thumb of the scroll bar of a page in a track `track` high: its top and its height; none if
/// the page fits.
fn page_thumb(list: &ListState, track: Pixels) -> Option<(Pixels, Pixels)> {
    let max = list.max_offset_for_scrollbar().y;
    if max <= px(0.) || track <= px(0.) {
        return None;
    }
    let top = (-list.scroll_px_offset_for_scrollbar().y).clamp(px(0.), max);
    let height = (track * (f32::from(track) / f32::from(track + max))).max(px(24.)).min(track);
    Some(((track - height) * (f32::from(top) / f32::from(max)), height))
}

/// The thumb of the scroll bar of an area in a track `track` wide: its left and its width; none if
/// the area fits.
fn area_thumb(handle: &ScrollHandle, track: Pixels) -> Option<(Pixels, Pixels)> {
    let max = handle.max_offset().x;
    let viewport = handle.bounds().size.width;
    if max <= px(0.) || track <= px(0.) || viewport <= px(0.) {
        return None;
    }
    let offset = (-handle.offset().x).clamp(px(0.), max);
    let width = (track * (f32::from(viewport) / f32::from(viewport + max))).max(px(24.)).min(track);
    Some(((track - width) * (f32::from(offset) / f32::from(max)), width))
}

/// The part of `code`, without its last line break, that the page lays out: its first lines.
fn shown_code(code: &str) -> &str {
    match code.match_indices('\n').nth(CODE_LINES - 1) {
        Some((end, _)) => &code[..end],
        None => code,
    }
}

/// The calls `text` gets for each segment of `block`, in order: what the preview draws as one run
/// of text. The second argument tells whether the segment is drawn up to its first lines — code,
/// HTML — and past them neither shown nor searched.
fn block_segments<'a>(block: &'a Block, text: &mut impl FnMut(&'a str, bool)) {
    let inlines = |content: &'a [Inline], text: &mut dyn FnMut(&'a str, bool)| {
        for inline in content {
            if let Inline::Text(run) = inline {
                text(&run.text, false);
            }
        }
    };
    match block {
        Block::Heading { content, .. } | Block::Paragraph(content) => inlines(content, text),
        Block::Code { code, .. } => text(code.strip_suffix('\n').unwrap_or(code), true),
        Block::Html(html) => text(html.strip_suffix('\n').unwrap_or(html), true),
        Block::Mermaid(_) | Block::Rule => {}
        Block::Quote(blocks) => blocks.iter().for_each(|block| block_segments(block, text)),
        Block::List { items, .. } => {
            items.iter().flat_map(|item| &item.blocks).for_each(|block| block_segments(block, text))
        }
        Block::Table { columns, header, rows } => {
            for row in std::iter::once(header).chain(rows) {
                for column in 0..columns.len().max(1) {
                    if let Some(content) = row.get(column) {
                        inlines(content, text);
                    }
                }
            }
        }
    }
}

/// The texts of the headings of `block`, the block `index` of the page, in order, with that index:
/// those in its lists and quotes too.
fn block_headings(block: &Block, index: usize, headings: &mut Vec<(usize, String)>) {
    match block {
        Block::Heading { content, .. } => {
            let text = content
                .iter()
                .filter_map(|inline| match inline {
                    Inline::Text(text) => Some(text.text.as_str()),
                    Inline::Image { .. } => None,
                })
                .collect();
            headings.push((index, text));
        }
        Block::Quote(blocks) => blocks.iter().for_each(|block| block_headings(block, index, headings)),
        Block::List { items, .. } => {
            items.iter().flat_map(|item| &item.blocks).for_each(|block| block_headings(block, index, headings))
        }
        _ => {}
    }
}

/// The sources of the diagrams of `block`, and the URLs of its images.
fn block_resources<'a>(block: &'a Block, sources: &mut Vec<&'a str>, urls: &mut Vec<&'a str>) {
    let mut inlines = |content: &'a [Inline]| {
        for inline in content {
            if let Inline::Image { url, .. } = inline {
                urls.push(url);
            }
        }
    };
    match block {
        Block::Mermaid(source) => sources.push(source),
        Block::Heading { content, .. } | Block::Paragraph(content) => inlines(content),
        Block::Table { header, rows, .. } => {
            std::iter::once(header).chain(rows).flatten().for_each(|cell| inlines(cell))
        }
        Block::Quote(blocks) => blocks.iter().for_each(|block| block_resources(block, sources, urls)),
        Block::List { items, .. } => {
            items.iter().flat_map(|item| &item.blocks).for_each(|block| block_resources(block, sources, urls))
        }
        Block::Code { .. } | Block::Html(_) | Block::Rule => {}
    }
}

/// The image of the file `path`, if it is one the page shows: a plain file, not too large, of a
/// kind GPUI draws; an SVG that refers to no other file.
fn read_picture(path: &Path) -> Picture {
    let modified = std::fs::metadata(path).ok().and_then(|metadata| metadata.modified().ok());
    let read = || {
        // Not a device, nor a pipe, which would be read forever or wait for a writer.
        if !std::fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let file = std::fs::File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > PICTURE_SIZE {
            return None;
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(PICTURE_SIZE).read_to_end(&mut bytes).ok()?;
        let format = picture_format(&bytes)?;
        if format == ImageFormat::Svg && !self_contained(&String::from_utf8_lossy(&bytes)) {
            return None;
        }
        let size = picture_size(format, &bytes);
        Some((Arc::new(Image::from_bytes(format, bytes)), size))
    };
    match read() {
        Some((image, size)) => Picture::Read(image, size, modified),
        None => Picture::Refused(modified),
    }
}

/// The size of the image `bytes` are, of the kind `format`, in pixels, as its header tells it: a
/// table gives an image in a cell the room it takes.
fn picture_size(format: ImageFormat, bytes: &[u8]) -> Option<Size<f32>> {
    let u16_be = |at: usize| Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as f32);
    let u16_le = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as f32);
    let u24_le = |at: usize| {
        let b = bytes.get(at..at + 3)?;
        Some((u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16) as f32)
    };
    let u32_be = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as f32);
    let i32_le = |at: usize| Some(i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?).unsigned_abs() as f32);
    let (width, height) = match format {
        ImageFormat::Png => (u32_be(16)?, u32_be(20)?),
        ImageFormat::Gif => (u16_le(6)?, u16_le(8)?),
        ImageFormat::Bmp => (i32_le(18)?, i32_le(22)?),
        ImageFormat::Webp => match bytes.get(12..16)? {
            b"VP8 " => (u16_le(26)? % 16384., u16_le(28)? % 16384.),
            b"VP8L" => {
                let bits = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
                ((bits & 0x3FFF) as f32 + 1., (bits >> 14 & 0x3FFF) as f32 + 1.)
            }
            b"VP8X" => (u24_le(24)? + 1., u24_le(27)? + 1.),
            _ => return None,
        },
        ImageFormat::Jpeg => {
            // The frame says it, after the segments before it.
            let mut at = 2;
            loop {
                let (marker, length) = (*bytes.get(at + 1)?, u16_be(at + 2)? as usize);
                if bytes[at] != 0xFF {
                    return None;
                }
                if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                    break (u16_be(at + 7)?, u16_be(at + 5)?);
                }
                at += 2 + length;
            }
        }
        ImageFormat::Svg => svg_size(&String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]))?,
        _ => return None,
    };
    (width > 0. && height > 0.).then(|| size(width, height))
}

/// The size of an SVG image, as its tag tells it: its width and its height in pixels, else those of
/// its view box.
fn svg_size(svg: &str) -> Option<(f32, f32)> {
    let start = svg.find("<svg")?;
    let tag = &svg[start..start + svg[start..].find('>')?];
    let attribute = |name: &str| {
        let at = tag.find(&format!(" {name}=\""))? + name.len() + 3;
        Some(&tag[at..at + tag[at..].find('"')?])
    };
    let pixels = |name: &str| attribute(name)?.trim().trim_end_matches("px").parse::<f32>().ok();
    match (pixels("width"), pixels("height")) {
        (Some(width), Some(height)) => Some((width, height)),
        _ => {
            let numbers: Vec<f32> = attribute("viewBox")?
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter_map(|number| number.parse().ok())
                .collect();
            match numbers[..] {
                [_, _, width, height] => Some((width, height)),
                _ => None,
            }
        }
    }
}

/// The list of the blocks of a page: every block measured, or those in view.
fn list_state(measure_all: bool) -> ListState {
    let list = ListState::new(0, ListAlignment::Top, px(600.));
    if measure_all { list.measure_all() } else { list }
}

/// The kind of the image `bytes` are, by how they start.
fn picture_format(bytes: &[u8]) -> Option<ImageFormat> {
    let format = match bytes {
        [0x89, b'P', b'N', b'G', ..] => ImageFormat::Png,
        [0xff, 0xd8, 0xff, ..] => ImageFormat::Jpeg,
        [b'G', b'I', b'F', b'8', ..] => ImageFormat::Gif,
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => ImageFormat::Webp,
        [b'B', b'M', ..] => ImageFormat::Bmp,
        [b'I', b'I', 0x2a, 0, ..] | [b'M', b'M', 0, 0x2a, ..] => ImageFormat::Tiff,
        [0, 0, 1, 0, ..] => ImageFormat::Ico,
        _ => {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
            let head = head.trim_start_matches('\u{feff}').trim_start();
            if head.starts_with('<') && head.contains("<svg") {
                ImageFormat::Svg
            } else {
                return None;
            }
        }
    };
    Some(format)
}

/// Whether the SVG `svg` refers to no file and no address: drawing it, resvg reads what it refers
/// to, on the network too.
fn self_contained(svg: &str) -> bool {
    let local = |reference: &str| {
        let reference = reference.trim().trim_matches(['"', '\'']).trim();
        reference.is_empty() || reference.starts_with('#') || reference.starts_with("data:")
    };
    let hrefs = svg.match_indices("href").all(|(at, _)| {
        let rest = svg[at + 4..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else { return true };
        let rest = rest.trim_start();
        let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else { return true };
        rest[1..].split(quote).next().is_none_or(local)
    });
    let urls = svg.match_indices("url(").all(|(at, _)| svg[at + 4..].split(')').next().is_none_or(local));
    hrefs && urls && !svg.contains("@import")
}

/// `range` cut by `selected` into parts, each with whether it is selected.
fn split(range: Range<usize>, selected: Option<Range<usize>>) -> Vec<(Range<usize>, bool)> {
    let Some(selected) = selected else { return vec![(range, false)] };
    let (from, to) = (selected.start.clamp(range.start, range.end), selected.end.clamp(range.start, range.end));
    [(range.start..from, false), (from..to, true), (to..range.end, false)]
        .into_iter()
        .filter(|(part, _)| !part.is_empty())
        .collect()
}

/// The boundary of a character of `text` at or before `offset`.
fn char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn highlight(style: Style, theme: &Theme) -> HighlightStyle {
    HighlightStyle {
        font_weight: style.strong.then_some(FontWeight::BOLD),
        font_style: style.emphasis.then_some(FontStyle::Italic),
        strikethrough: style.strikethrough.then_some(StrikethroughStyle { thickness: px(1.), color: None }),
        underline: style.link.then_some(UnderlineStyle { thickness: px(1.), color: None, wavy: false }),
        color: style.link.then(|| color(theme.accent)),
        background_color: style.code.then(|| color(theme.editor.gutter)),
        ..HighlightStyle::default()
    }
}

/// Text of one style, as code is.
fn plain(text: &str) -> Text {
    Text {
        text: text.to_owned(),
        runs: vec![markdown::Run { range: 0..text.len(), style: Style::default() }],
        links: Vec::new(),
    }
}

fn color(rgb_value: u32) -> Hsla {
    rgb(rgb_value).into()
}

/// The size of the text of the page: a little larger than that of the editor.
fn text_size(cx: &App) -> Pixels {
    px(EditorSettings::current(cx).font_size.max(12.) + 2.)
}

/// The font of code: that of the editor.
fn monospace(cx: &App) -> SharedString {
    EditorSettings::current(cx).font.unwrap_or_else(|| system_font().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_cuts_runs() {
        assert_eq!(split(0..10, None), [(0..10, false)]);
        assert_eq!(split(0..10, Some(2..5)), [(0..2, false), (2..5, true), (5..10, false)]);
        assert_eq!(split(4..8, Some(0..6)), [(4..6, true), (6..8, false)]);
        assert_eq!(split(4..8, Some(8..9)), [(4..8, false)]);
        assert_eq!(split(4..8, Some(0..20)), [(4..8, true)]);
        // Inside a character a cut goes back to where it starts.
        assert_eq!(char_boundary("аб", 1), 0);
        assert_eq!(char_boundary("аб", 3), 2);
        assert_eq!(char_boundary("аб", 9), 4);
    }

    #[test]
    fn segments_follow_the_order_of_drawing() {
        let blocks = markdown::parse(
            "# a\n\nb ![i](x.png) c\n\n- d\n  > e\n\n| f | g |\n|---|---|\n| h |\n\n```mermaid\nx\n```\n\n```\ni\n```",
        );
        let mut segments = Vec::new();
        for block in &blocks {
            block_segments(block, &mut |text, _| segments.push(text.to_owned()));
        }
        assert_eq!(segments, ["a", "b ", " c", "d", "e", "f", "g", "h", "i"]);
        let (mut sources, mut urls) = (Vec::new(), Vec::new());
        for block in &blocks {
            block_resources(block, &mut sources, &mut urls);
        }
        assert_eq!((sources, urls), (vec!["x\n"], vec!["x.png"]));
    }

    #[test]
    fn the_text_of_the_page_lies_segment_after_segment() {
        let page = PageText::new(&["ab", "", "кот"]);
        assert_eq!(page.text, "ab\n\nкот");
        assert_eq!(page.starts, [0, 3, 4]);
        // Every boundary of a character maps to a place and back.
        for offset in (0..=page.text.len()).filter(|&offset| page.text.is_char_boundary(offset)) {
            let place = page.place(offset).unwrap();
            assert_eq!(page.offset(place), Some(offset), "at {offset}");
        }
        assert_eq!(page.place(0), Some(Place { segment: 0, offset: 0 }));
        assert_eq!(page.place(2), Some(Place { segment: 0, offset: 2 }));
        assert_eq!(page.place(3), Some(Place { segment: 1, offset: 0 }));
        assert_eq!(page.place(4), Some(Place { segment: 2, offset: 0 }));
        assert_eq!(page.place(10), Some(Place { segment: 2, offset: 6 }));
        // Inside a character the place goes back to where it starts.
        assert_eq!(page.place(7), Some(Place { segment: 2, offset: 2 }));
        // Empty page: no places, no offsets.
        let empty = PageText::default();
        assert_eq!(empty.text, "");
        assert_eq!(empty.place(0), None);
        assert_eq!(empty.offset(Place::default()), None);
    }

    #[test]
    fn a_selection_of_the_page_is_gathered_up_to_a_limit() {
        let page = PageText::new(&["ab", "код", "cd"]);
        assert_eq!(page.text, "ab\nкод\ncd");
        assert_eq!(page.slice(0..page.text.len(), 100).as_deref(), Some("ab\nкод\ncd"));
        assert_eq!(page.slice(0..2, 100).as_deref(), Some("ab"));
        assert_eq!(page.slice(3..9, 100).as_deref(), Some("код"));
        assert_eq!(page.slice(3..page.text.len(), 100).as_deref(), Some("код\ncd"));
        // Too long: told before anything is gathered, one huge segment too.
        assert_eq!(page.slice(0..page.text.len(), 5), None);
        let huge = "x".repeat(50);
        let one = PageText::new(&[huge.as_str()]);
        assert_eq!(one.slice(0..50, 10), None);
        assert_eq!(page.slice(0..0, 100), None);
    }

    #[test]
    fn a_place_past_the_part_shown_ends_where_that_part_ends() {
        // The segments of the page are what is shown of them: a place past that is its end.
        let page = PageText::new(&["ab", "cd"]);
        assert_eq!(page.offset(Place { segment: 0, offset: 50 }), Some(2));
        assert_eq!(page.offset(Place { segment: 1, offset: 3 }), Some(5));
        assert_eq!(page.offset(Place { segment: 2, offset: 0 }), None);
        assert_eq!(page.place(2), Some(Place { segment: 0, offset: 2 }));
        assert_eq!(page.place(3), Some(Place { segment: 1, offset: 0 }));
    }

    #[test]
    fn code_is_shown_up_to_its_first_lines() {
        let lines: String = (0..CODE_LINES + 5).map(|line| format!("line {line}\n")).collect();
        let shown = shown_code(lines.strip_suffix('\n').unwrap_or(&lines));
        assert_eq!(shown.lines().count(), CODE_LINES);
        assert!(shown.starts_with("line 0\n"));
        assert!(shown.ends_with(&format!("line {}", CODE_LINES - 1)));
        assert_eq!(shown_code("старый\nтекст"), "старый\nтекст");
        assert_eq!(shown_code(""), "");
    }

    #[test]
    fn pictures_by_their_kind() {
        assert_eq!(picture_format(b"\x89PNG\r\n\x1a\n"), Some(ImageFormat::Png));
        assert_eq!(picture_format(b"\xff\xd8\xff\xe0"), Some(ImageFormat::Jpeg));
        assert_eq!(picture_format(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::Webp));
        assert_eq!(picture_format(b"\xef\xbb\xbf<?xml version=\"1.0\"?>\n<svg xmlns=\"\"/>"), Some(ImageFormat::Svg));
        assert_eq!(picture_format(b"not an image"), None);
        assert_eq!(picture_format(b""), None);
    }

    #[test]
    fn pictures_tell_their_size() {
        let png =
            [b"\x89PNG\r\n\x1a\n".as_slice(), &[0, 0, 0, 13], b"IHDR", &640u32.to_be_bytes(), &480u32.to_be_bytes()]
                .concat();
        assert_eq!(picture_size(ImageFormat::Png, &png), Some(size(640., 480.)));
        let gif = [b"GIF89a".as_slice(), &32u16.to_le_bytes(), &16u16.to_le_bytes()].concat();
        assert_eq!(picture_size(ImageFormat::Gif, &gif), Some(size(32., 16.)));
        // A segment of JPEG before its frame.
        let jpeg = [
            &[0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0][..],
            &[0xFF, 0xC0, 0, 17, 8],
            &200u16.to_be_bytes(),
            &300u16.to_be_bytes(),
        ]
        .concat();
        assert_eq!(picture_size(ImageFormat::Jpeg, &jpeg), Some(size(300., 200.)));
        assert_eq!(svg_size(r#"<svg xmlns="x" width="120px" height="40">"#), Some((120., 40.)));
        assert_eq!(svg_size(r#"<?xml?><svg viewBox="0 0 64,32">"#), Some((64., 32.)));
        assert_eq!(svg_size("<svg>"), None);
        assert_eq!(picture_size(ImageFormat::Png, b"\x89PNG"), None);
        assert_eq!(picture_size(ImageFormat::Jpeg, &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), None);
    }

    #[test]
    fn svg_that_refers_elsewhere_is_not_drawn() {
        assert!(self_contained(
            r##"<svg><use href="#a"/><rect fill="url(#g)"/><image href="data:image/png;base64,AA"/></svg>"##
        ));
        assert!(!self_contained(r#"<svg><image href="file:///etc/x.png"/></svg>"#));
        assert!(!self_contained(r#"<svg><image xlink:href = 'https://a/b.png'/></svg>"#));
        assert!(!self_contained(r#"<svg><image href="//host/share/a.png"/></svg>"#));
        assert!(!self_contained(r#"<svg><rect style="fill: url(other.svg#g)"/></svg>"#));
        assert!(!self_contained(r#"<svg><style>@import "a.css";</style></svg>"#));
    }

    #[test]
    fn only_plain_files_are_read() {
        let dir = std::env::temp_dir().join(format!("migpad-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert!(matches!(read_picture(&png), Picture::Read(..)));
        let text = dir.join("a.txt");
        std::fs::write(&text, b"text").unwrap();
        assert!(matches!(read_picture(&text), Picture::Refused(_)));
        assert!(matches!(read_picture(&dir), Picture::Refused(_)));
        assert!(matches!(read_picture(&dir.join("none.png")), Picture::Refused(None)));
        #[cfg(unix)]
        assert!(matches!(read_picture(Path::new("/dev/zero")), Picture::Refused(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
