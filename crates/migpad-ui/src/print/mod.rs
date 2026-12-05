//! Pages of a document for paper: the text of the document, or its Markdown laid out as the
//! preview lays it out — headings, lists, quotes, tables, code, images and Mermaid diagrams — on
//! sheets of the paper, wrapped to the room between their margins, broken into pages, and drawn as
//! pixels at 300 DPI. Nothing of GPUI: the pages are laid out and drawn in a background thread,
//! and tests lay them out without a window.

mod markdown;
pub mod pdf;

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, LayoutRun, Metrics, Shaping, Style as FontStyle, SwashCache, SwashContent,
    SwashImage, UnderlineStyle, Weight, Wrap,
};
use migpad_core::markdown as md;
use migpad_editor::system_font;
use tiny_skia::{FilterQuality, Paint, Pixmap, PixmapPaint, Rect as SkRect, Transform};

use crate::theme::LIGHT;

/// The points of a millimeter: typographic points, 72 to an inch.
const MM: f32 = 72.0 / 25.4;
/// The logical pixels of a point: the layout is in pixels of 96 to an inch, as the preview is.
const PX: f32 = 96.0 / 72.0;
/// The pixels of a page drawn on paper, to the logical pixels of the layout: 300 DPI.
const RASTER: f32 = 300.0 / 96.0;
/// The fonts of the system, for resvg to draw the text of SVG: Mermaid diagrams and images that
/// are SVG. They are found once: it takes a while.
static SVG_FONTS: std::sync::LazyLock<Arc<fontdb::Database>> = std::sync::LazyLock::new(|| {
    let mut fonts = fontdb::Database::new();
    fonts.load_system_fonts();
    Arc::new(fonts)
});

/// The options of resvg: the fonts of the system, as the SVG of a diagram has them.
fn svg_options() -> usvg::Options<'static> {
    usvg::Options { fontdb: SVG_FONTS.clone(), ..usvg::Options::default() }
}
/// The least room under the text of a page, where the number of the page goes: 15 millimeters.
const FOOTER_ROOM: f32 = 15.0 * MM;
/// How far from the bottom edge the number of the page is: 8 millimeters.
const FOOTER_DEPTH: f32 = 8.0 * MM;
/// The size of the number of a page: 9 points.
const FOOTER_SIZE: f32 = 9.0 * PX;
/// The largest file an image is read from, as the preview has it.
const PICTURE_SIZE: u64 = 32 << 20;
/// How many pages are kept drawn: the print panel draws a page again as it shows.
const CACHED_PAGES: usize = 2;
/// How many lines are laid out between checks that printing was cancelled.
const CANCEL_STEP: usize = 256;

/// The fonts of printing and the width of a tab.
#[derive(Clone, Debug, PartialEq)]
pub struct PrintStyle {
    /// The font of the text of a document of Markdown: the system one of the interface.
    pub prose_font: String,
    /// The font of the text of a document and of code: that of the editor.
    pub mono_font: String,
    /// The size of the text of the editor, in pixels.
    pub font_size: f32,
    /// Columns between tab stops.
    pub tab_width: usize,
}

impl PrintStyle {
    /// The style of the editor: its font — or the monospace font of the system — its size, and the
    /// width of a tab.
    pub fn new(font: Option<&str>, font_size: f32, tab_width: usize) -> PrintStyle {
        PrintStyle {
            prose_font: prose_font(),
            mono_font: font.map_or_else(|| system_font().to_owned(), str::to_owned),
            font_size: font_size.max(1.0),
            tab_width: tab_width.max(1),
        }
    }

    /// The size of the text of a page of Markdown: a little larger than that of the editor, as in
    /// the preview.
    fn text_size(&self) -> f32 {
        self.font_size.max(12.0) + 2.0
    }
}

/// The font of the text of Markdown: the system font of the interface, which resvg finds too.
fn prose_font() -> String {
    if cfg!(target_os = "macos") {
        ".SF NS".to_owned()
    } else if cfg!(target_os = "windows") {
        "Segoe UI".to_owned()
    } else {
        "DejaVu Sans".to_owned()
    }
}

/// What is printed.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// A document of text: each line of it.
    Text(String),
    /// A document of Markdown, whose images with a relative path are in `folder`, and what comes
    /// before what is wrong with a diagram.
    Markdown { text: String, folder: Option<PathBuf>, diagram_error: String },
}

/// The paper, and the margins of its text, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageSetup {
    pub width: f32,
    pub height: f32,
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl PageSetup {
    /// A sheet of A4, with 15 millimeters of margins.
    pub fn a4() -> PageSetup {
        let margin = 15.0 * MM;
        PageSetup { width: 210.0 * MM, height: 297.0 * MM, left: margin, top: margin, right: margin, bottom: margin }
    }

    /// The same paper with the room under the text that a page needs for its number, and no
    /// margin past the edges.
    pub fn fit(mut self) -> PageSetup {
        // The number of the page is at the bottom: the text ends above it.
        self.bottom = self.bottom.max(FOOTER_ROOM).min((self.height - 36.0).max(FOOTER_ROOM));
        for margin in [&mut self.left, &mut self.right, &mut self.top] {
            *margin = margin.max(0.0);
        }
        self
    }

    /// The width and the height of the paper in the pixels of the layout.
    pub fn page_px(&self) -> (f32, f32) {
        (self.width * PX, self.height * PX)
    }

    fn content_left(&self) -> f32 {
        self.left * PX
    }

    fn content_top(&self) -> f32 {
        self.top * PX
    }

    /// The width and the height of the room of the text, in the pixels of the layout.
    fn content_px(&self) -> (f32, f32) {
        ((self.width - self.left - self.right).max(18.0) * PX, (self.height - self.top - self.bottom).max(18.0) * PX)
    }
}

/// Whether printing was cancelled: what lays the pages out and draws them stops.
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    /// Stops the work: what is laid out or drawn ends, and nothing is printed.
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// A document laid out on pages of `setup`, ready to be drawn and printed.
pub struct PrintLayout {
    style: PrintStyle,
    setup: PageSetup,
    pages: Vec<Page>,
    paras: Vec<Para>,
    tables: Vec<Table>,
    fonts: FontSystem,
    swash: SwashCache,
    /// The pages drawn lately, by their numbers.
    drawn: Vec<(usize, Arc<Pixmap>)>,
}

impl PrintLayout {
    /// Lays `source` out on the pages of `setup`; `None` if printing was cancelled on the way.
    pub fn new(source: &Source, style: PrintStyle, setup: PageSetup, cancel: &Cancel) -> Option<PrintLayout> {
        let setup = setup.fit();
        let (content_width, content_height) = setup.content_px();
        let mut fonts = FontSystem::new();
        let (mut paras, mut tables, mut pieces) = (Vec::new(), Vec::new(), Vec::new());
        let done = match source {
            Source::Text(text) => {
                text_flow(text, &style, &mut fonts, content_width, &mut paras, &mut pieces, cancel);
                !cancel.stopped()
            }
            Source::Markdown { text, folder, diagram_error } => markdown::flow(
                &mut Flow {
                    style: &style,
                    fonts: &mut fonts,
                    width: content_width,
                    height: content_height,
                    folder: folder.as_deref(),
                    diagram_error,
                    paras: &mut paras,
                    tables: &mut tables,
                    pieces: &mut pieces,
                    cancel,
                },
                text,
            ),
        };
        if !done {
            return None;
        }
        let pages = paginate(pieces, content_height);
        Some(PrintLayout { style, setup, pages, paras, tables, fonts, swash: SwashCache::new(), drawn: Vec::new() })
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn setup(&self) -> PageSetup {
        self.setup
    }

    /// Whether the pages have their numbers printed: on a page alone there is none.
    pub fn numbered(&self) -> bool {
        self.page_count() > 1
    }

    /// The page at `index`, drawn: the pixels of it at 300 DPI, white behind them.
    pub fn render_page(&mut self, index: usize) -> Option<Arc<Pixmap>> {
        if let Some((_, page)) = self.drawn.iter().find(|(at, _)| *at == index) {
            return Some(page.clone());
        }
        let pieces = self.pages.get(index)?.pieces.clone();
        let (width, height) = self.setup.page_px();
        let raster = (width * RASTER).round().max(1.0) as u32;
        let height = (height * RASTER).round().max(1.0) as u32;
        let mut pixmap = Pixmap::new(raster, height)?;
        pixmap.fill(tiny_skia::Color::WHITE);
        let mut renderer = Renderer {
            pixmap: &mut pixmap,
            fonts: &mut self.fonts,
            swash: &mut self.swash,
            paras: &self.paras,
            tables: &self.tables,
            style: &self.style,
            left: self.setup.content_left(),
            top: self.setup.content_top(),
        };
        for piece in &pieces {
            renderer.piece(piece);
        }
        // The glyphs of another page: those of this one are not found again.
        self.swash.image_cache.clear();
        if self.numbered() {
            self.draw_footer(&mut pixmap, index);
        }
        let page = Arc::new(pixmap);
        self.drawn.insert(0, (index, page.clone()));
        self.drawn.truncate(CACHED_PAGES);
        Some(page)
    }

    /// The number of the page, "2 / 5", under the text, in the system font of 9 points.
    fn draw_footer(&mut self, pixmap: &mut Pixmap, index: usize) {
        let text = format!("{} / {}", index + 1, self.page_count());
        let para = Para::plain(text, FontRole::Prose, FOOTER_SIZE, FOOTER_SIZE * 1.3, LIGHT.text_muted);
        let buffer = shape(&para, &self.style, &mut self.fonts);
        let (width, height) = self.setup.page_px();
        let Some(run) = buffer.layout_runs().next() else { return };
        let x = (width - run.line_w) / 2.0;
        let baseline = height - FOOTER_DEPTH * PX;
        let mut renderer = Renderer {
            pixmap,
            fonts: &mut self.fonts,
            swash: &mut self.swash,
            paras: std::slice::from_ref(&para),
            tables: &[],
            style: &self.style,
            left: 0.0,
            top: 0.0,
        };
        renderer.run(&para, &run, x, baseline - run.line_y);
    }

    /// The pages as a PDF, drawn one at a time: for the programs of Linux.
    pub fn write_pdf(&mut self, out: &mut impl std::io::Write, title: &str) -> std::io::Result<()> {
        let pages = self.page_count();
        let size = (self.setup.width, self.setup.height);
        pdf::write(out, pages, size, title, |index| self.render_page(index))
    }
}

// ---------- the text of a document ----------

/// Lines of a text, one after another, as the pages fit them.
fn text_flow(
    text: &str,
    style: &PrintStyle,
    fonts: &mut FontSystem,
    width: f32,
    paras: &mut Vec<Para>,
    pieces: &mut Vec<Piece>,
    cancel: &Cancel,
) {
    let line_height = style.font_size * 1.4;
    for (at, line) in split_lines(text).into_iter().enumerate() {
        if at % CANCEL_STEP == CANCEL_STEP - 1 && cancel.stopped() {
            return;
        }
        let line = visible(line);
        if line.is_empty() {
            // An empty line takes the room of one, without one to draw.
            pieces.push(Piece::blank(line_height));
            continue;
        }
        let para = Para::plain(line, FontRole::Mono, style.font_size, line_height, LIGHT.text);
        let at = paras.len();
        paras.push(para);
        emit_lines(fonts, paras, at, width, 0.0, style, None, pieces);
    }
}

/// The lines of `text`, whatever breaks them: LF, CRLF, or CR.
fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let break_len = match c {
            '\r' => {
                if chars.peek().is_some_and(|(_, next)| *next == '\n') {
                    chars.next();
                    2
                } else {
                    1
                }
            }
            '\n' => 1,
            _ => continue,
        };
        lines.push(&text[start..at]);
        start = at + break_len;
    }
    // The last break of all does not make a line: a text ends with one.
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `text` without the characters no page draws: those of control, but a tab, which takes room,
/// and the joiners and selectors of variants, which take none.
fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| {
            *c == '\t'
                || (!c.is_control()
                    && !matches!(c, '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{2060}'..='\u{2064}' | '\u{FE00}'..='\u{FE0F}'))
        })
        .collect()
}

// ---------- the pieces of a page ----------

/// A paragraph of the layout, laid out at its width: text and the styles of its parts.
struct Para {
    text: String,
    spans: Vec<Span>,
    font: FontRole,
    size: f32,
    line_height: f32,
    color: u32,
    /// The width it wraps to; none — as wide as it is.
    width: Option<f32>,
    /// The line of a quote it is in, at the left of the mark of the quote, from the left of the
    /// text: the mark is drawn from the top of each of its lines to the bottom.
    quote: Option<f32>,
}

impl Para {
    fn plain(text: String, font: FontRole, size: f32, line_height: f32, color: u32) -> Para {
        let len = text.len();
        Para {
            text,
            spans: vec![Span { range: 0..len, ..Span::plain() }],
            font,
            size,
            line_height,
            color,
            width: None,
            quote: None,
        }
    }

    fn style_at(&self, span: usize) -> Span {
        self.spans.get(span).cloned().unwrap_or_default()
    }
}

/// The font a paragraph is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontRole {
    Prose,
    Mono,
}

/// A part of a paragraph with one style, as a byte range.
#[derive(Clone, Debug, Default)]
struct Span {
    range: Range<usize>,
    strong: bool,
    italic: bool,
    /// Code, in the monospace font, on a background of its own.
    code: bool,
    /// The text of a link, underlined and in the color of links.
    link: bool,
    strikethrough: bool,
}

impl Span {
    fn plain() -> Span {
        Span::default()
    }
}

/// A piece of a page, one under another: a line of text, a rectangle behind it or under it, an
/// image, a row of a table.
#[derive(Clone)]
struct Piece {
    /// The room it takes on its page.
    height: f32,
    /// Whether it must not be the last on its page: a heading, the marker of an item.
    keep: bool,
    kind: PieceKind,
}

impl Piece {
    fn space(height: f32) -> Piece {
        Piece { height, keep: false, kind: PieceKind::Space }
    }

    /// A line with nothing on it: room of its own, which is not dropped at the top of a page, as
    /// the room between blocks is.
    fn blank(height: f32) -> Piece {
        Piece { height, keep: false, kind: PieceKind::Blank }
    }

    fn is_space(&self) -> bool {
        matches!(self.kind, PieceKind::Space)
    }
}

#[derive(Clone)]
enum PieceKind {
    /// Room between blocks, which the top of a page has none of.
    Space,
    /// A line with nothing on it.
    Blank,
    /// The `line`-th line of the paragraph `para`, at `x` from the left of the text, on a
    /// background of its own if it has one — a line of a block of code.
    Line { para: usize, line: usize, x: f32, background: Option<(f32, f32, u32)> },
    /// A rectangle, its top `y` under the top of the piece.
    Rect { x: f32, y: f32, width: f32, height: f32, color: u32 },
    /// An image or a diagram.
    Picture { x: f32, width: f32, height: f32, source: PictureSource },
    /// A row of a table: the header at 0.
    TableRow { table: usize, row: usize },
}

/// What an image of a page is drawn from.
#[derive(Clone, Debug, PartialEq)]
enum PictureSource {
    /// A file of an image, read when the page is drawn.
    File(PathBuf),
    /// SVG: a Mermaid diagram, or an image that is SVG.
    Svg(Arc<str>),
}

/// A piece of a page in its place: `y` from the top of the text.
#[derive(Clone)]
struct Placed {
    y: f32,
    height: f32,
    kind: PieceKind,
}

/// A page: its pieces, one under another, from the top of the text.
#[derive(Default)]
struct Page {
    pieces: Vec<Placed>,
}

/// The room of the pieces of a document on pages of the height `height`: a heading moves with
/// what it heads, a row of a table brings the header of the table to the top of its page.
fn paginate(pieces: Vec<Piece>, height: f32) -> Vec<Page> {
    let mut pages = Vec::new();
    let mut page = Page::default();
    let mut y = 0.0;
    let mut headers: std::collections::HashMap<usize, Piece> = std::collections::HashMap::new();
    let mut index = 0;
    while index < pieces.len() {
        let piece = &pieces[index];
        if piece.is_space() {
            // The room above the first piece of a page, and that which does not fit, goes.
            if y == 0.0 || y + piece.height > height {
                index += 1;
                continue;
            }
            page.pieces.push(Placed { y, height: piece.height, kind: PieceKind::Space });
            y += piece.height;
            index += 1;
            continue;
        }
        if let PieceKind::TableRow { table, row: 0 } = piece.kind {
            headers.insert(table, piece.clone());
        }
        // A heading or a marker of a list stays with what follows it — and a heading after it
        // with what follows that.
        let needed = piece.height
            + pieces[index + 1..]
                .iter()
                .filter(|piece| !piece.is_space())
                .take_while(|piece| piece.keep)
                .map(|piece| piece.height)
                .sum::<f32>()
            + pieces[index + 1..]
                .iter()
                .find(|piece| !piece.is_space() && !piece.keep)
                .map_or(0.0, |piece| piece.height);
        let keeps = piece.keep && y > 0.0 && y + needed > height;
        let fits = y + piece.height <= height;
        if !fits || keeps {
            pages.push(std::mem::take(&mut page));
            y = 0.0;
            // A row of a table goes on under the header of its table, on every page.
            if let PieceKind::TableRow { table, row } = piece.kind
                && row > 0
                && let Some(header) = headers.get(&table)
            {
                y = header.height;
                page.pieces.push(Placed { y: 0.0, height: header.height, kind: header.kind.clone() });
            }
        }
        page.pieces.push(Placed { y, height: piece.height, kind: piece.kind.clone() });
        y += piece.height;
        index += 1;
    }
    pages.push(page);
    pages
}

// ---------- shaping ----------

/// `para` laid out at its width, in the fonts of the system.
fn shape(para: &Para, style: &PrintStyle, fonts: &mut FontSystem) -> Buffer {
    let metrics = Metrics::new(para.size, para.line_height);
    let mut buffer = Buffer::new(fonts, metrics);
    buffer.set_wrap(Wrap::WordOrGlyph);
    // Tabs take room up to the next stop, of the width of a space of the font.
    buffer.set_tab_width(style.tab_width.min(u16::MAX as usize) as u16);
    buffer.set_size(para.width, None);
    let prose = Family::Name(&style.prose_font);
    let mono = Family::Name(&style.mono_font);
    let default = Attrs::new()
        .family(match para.font {
            FontRole::Prose => prose,
            FontRole::Mono => mono,
        })
        .color(rgb(para.color));
    let spans: Vec<(&str, Attrs)> = para
        .spans
        .iter()
        .enumerate()
        .filter(|(_, span)| span.range.start < span.range.end && span.range.end <= para.text.len())
        .map(|(index, span)| {
            let mut attrs = Attrs::new()
                .family(if span.code { mono } else { prose })
                .color(rgb(if span.link { LIGHT.accent } else { para.color }))
                .metadata(index);
            if span.strong {
                attrs = attrs.weight(Weight::BOLD);
            }
            if span.italic {
                attrs = attrs.style(FontStyle::Italic);
            }
            if span.link {
                attrs = attrs.underline(UnderlineStyle::Single);
            }
            if span.strikethrough {
                attrs = attrs.strikethrough();
            }
            (&para.text[span.range.clone()], attrs)
        })
        .collect();
    buffer.set_rich_text(spans, &default, Shaping::Advanced, None);
    buffer.shape_until_scroll(fonts, false);
    buffer
}

fn rgb(color: u32) -> cosmic_text::Color {
    let [_, r, g, b] = color.to_be_bytes();
    cosmic_text::Color::rgb(r, g, b)
}

/// The lines of the paragraph `at` at the room `width`, from `x` — a heading, a paragraph of a
/// quote, which has its mark at `quote` — into `pieces`. A paragraph without a line takes the room
/// of one.
#[allow(clippy::too_many_arguments)]
fn emit_lines(
    fonts: &mut FontSystem,
    paras: &mut [Para],
    at: usize,
    width: f32,
    x: f32,
    style: &PrintStyle,
    quote: Option<f32>,
    pieces: &mut Vec<Piece>,
) {
    let para = &mut paras[at];
    para.width = Some(width);
    para.quote = quote;
    let buffer = shape(para, style, fonts);
    let line_height = para.line_height;
    let mut lines = 0;
    for (line, run) in buffer.layout_runs().enumerate() {
        lines += 1;
        let kind = PieceKind::Line { para: at, line, x, background: None };
        pieces.push(Piece { height: run.line_height, keep: false, kind });
    }
    if lines == 0 {
        pieces.push(Piece::space(line_height));
    }
}

// ---------- drawing ----------

/// What draws the pieces of a page onto its pixels.
struct Renderer<'a> {
    pixmap: &'a mut Pixmap,
    fonts: &'a mut FontSystem,
    swash: &'a mut SwashCache,
    paras: &'a [Para],
    tables: &'a [Table],
    style: &'a PrintStyle,
    /// Where the text starts on the page, in the pixels of the layout, from the top left.
    left: f32,
    top: f32,
}

impl Renderer<'_> {
    fn piece(&mut self, piece: &Placed) {
        match &piece.kind {
            PieceKind::Space | PieceKind::Blank => {}
            PieceKind::Line { para, line, x, background } => {
                if let Some((x, width, color)) = *background {
                    self.rect(x, piece.y, width, piece.height, color);
                }
                let para = &self.paras[*para];
                let buffer = shape(para, self.style, self.fonts);
                let Some(run) = buffer.layout_runs().nth(*line) else { return };
                // The run keeps where its line is in the paragraph: the piece tells where that is.
                self.run(para, &run, *x, piece.y - run.line_top);
            }
            PieceKind::Rect { x, y, width, height, color } => self.rect(*x, piece.y + *y, *width, *height, *color),
            PieceKind::Picture { x, width, height, source } => {
                self.picture(*x, piece.y, *width, *height, source);
            }
            PieceKind::TableRow { table, row } => self.table_row(*table, *row, piece.y),
        }
    }

    /// The rectangle `(x, y, width, height)` from the top left of the text, in the pixels of the
    /// page.
    fn rect(&mut self, x: f32, y: f32, width: f32, height: f32, color: u32) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        let (x, y) = ((self.left + x) * RASTER, (self.top + y) * RASTER);
        let Some(rect) = SkRect::from_xywh(x, y, width * RASTER, height * RASTER) else { return };
        let mut paint = Paint::default();
        paint.set_color_rgba8((color >> 16) as u8, (color >> 8) as u8, color as u8, 255);
        self.pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }

    /// The line of `run`, at `x` from the left of the text and `y` from its top.
    fn run(&mut self, para: &Para, run: &LayoutRun, x: f32, y: f32) {
        // Code in the text has a background of its own, behind its glyphs.
        if para.spans.iter().any(|span| span.code) {
            let mut start: Option<f32> = None;
            let mut end = 0.0;
            for glyph in run.glyphs {
                let code = para.style_at(glyph.metadata).code;
                let (left, right) = (glyph.x, glyph.x + glyph.w);
                match (code, start) {
                    (true, None) => {
                        start = Some(left);
                        end = right;
                    }
                    (true, Some(_)) => end = end.max(right),
                    (false, Some(from)) => {
                        self.rect(from + x, y + run.line_top, end - from, run.line_height, LIGHT.editor.gutter);
                        start = None;
                    }
                    (false, None) => {}
                }
            }
            if let Some(from) = start {
                self.rect(from + x, y + run.line_top, end - from, run.line_height, LIGHT.editor.gutter);
            }
        }
        // The mark of a quote, from the top of its line to its bottom.
        if let Some(quote) = para.quote {
            self.rect(quote, y + run.line_top, 3.0, run.line_height, LIGHT.border);
        }
        let origin_x = (self.left + x) * RASTER;
        let origin_y = (self.top + y) * RASTER;
        for glyph in run.glyphs {
            let color = if para.style_at(glyph.metadata).link { LIGHT.accent } else { para.color };
            let physical = glyph.physical((origin_x, origin_y + run.line_y * RASTER), RASTER);
            let Some(image) = self.swash.get_image(self.fonts, physical.cache_key) else { continue };
            let image = image.clone();
            let at = (physical.x + image.placement.left, physical.y - image.placement.top);
            self.glyph(at, &image, color);
        }
        // Underlines and strikethroughs of the line.
        for span in run.decorations {
            let glyphs = &run.glyphs[span.glyph_range.clone()];
            if glyphs.is_empty() {
                continue;
            }
            let first = glyphs.iter().fold(f32::INFINITY, |left, glyph| left.min(glyph.x));
            let last = glyphs.iter().fold(f32::NEG_INFINITY, |right, glyph| right.max(glyph.x + glyph.w));
            let color = if para.style_at(glyphs[0].metadata).link { LIGHT.accent } else { para.color };
            let data = &span.data;
            let size = span.font_size;
            let thickness = |thickness: f32| (thickness * size).max(1.0);
            if data.text_decoration.underline != UnderlineStyle::None {
                let y = y + run.line_y - data.underline_metrics.offset * size;
                self.rect(first + x, y, last - first, thickness(data.underline_metrics.thickness), color);
            }
            if data.text_decoration.strikethrough {
                let y = y + run.line_y - data.strikethrough_metrics.offset * size;
                self.rect(first + x, y, last - first, thickness(data.strikethrough_metrics.thickness), color);
            }
        }
    }

    /// The glyph of `image` at `(x, y)` of the page: its pixels blended onto those there, which
    /// are theirs premultiplied by their alpha, as tiny-skia keeps them.
    fn glyph(&mut self, (x, y): (i32, i32), image: &SwashImage, color: u32) {
        let (width, height) = (self.pixmap.width() as i32, self.pixmap.height() as i32);
        let stride = width as usize * 4;
        let data = self.pixmap.data_mut();
        let (r, g, b) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
        for row in 0..image.placement.height as i32 {
            let y = y + row;
            if y < 0 || y >= height {
                continue;
            }
            for column in 0..image.placement.width as i32 {
                let x = x + column;
                if x < 0 || x >= width {
                    continue;
                }
                let at = y as usize * stride + x as usize * 4;
                let in_image = (row * image.placement.width as i32 + column) as usize;
                match image.content {
                    SwashContent::Mask => {
                        let alpha = u32::from(image.data[in_image]);
                        if alpha == 0 {
                            continue;
                        }
                        blend(
                            data,
                            at,
                            (r * alpha / 255) as u8,
                            (g * alpha / 255) as u8,
                            (b * alpha / 255) as u8,
                            alpha,
                        );
                    }
                    SwashContent::Color => {
                        let pixel = &image.data[in_image * 4..in_image * 4 + 4];
                        blend(data, at, pixel[0], pixel[1], pixel[2], u32::from(pixel[3]));
                    }
                    SwashContent::SubpixelMask => {}
                }
            }
        }
    }

    /// An image or a diagram, from `(x, y)` from the top left of the text, `width` and `height` of
    /// the layout: its pixels at the scale of the page.
    fn picture(&mut self, x: f32, y: f32, width: f32, height: f32, source: &PictureSource) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        let (x, y) = ((self.left + x) * RASTER, (self.top + y) * RASTER);
        let at = Transform::from_translate(x, y);
        let svg = |tree: &usvg::Tree| {
            let size = tree.size();
            (size.width() > 0.0 && size.height() > 0.0)
                .then(|| Transform::from_scale(width * RASTER / size.width(), height * RASTER / size.height()))
        };
        match source {
            PictureSource::Svg(text) => {
                let Ok(tree) = usvg::Tree::from_str(text, &svg_options()) else { return };
                if let Some(scale) = svg(&tree) {
                    resvg::render(&tree, at.pre_concat(scale), &mut self.pixmap.as_mut());
                }
            }
            PictureSource::File(path) => {
                let Some(bytes) = read_picture(path) else { return };
                if picture_kind(&bytes) == PictureKind::Svg {
                    let Ok(tree) = usvg::Tree::from_data(&bytes, &svg_options()) else { return };
                    if let Some(scale) = svg(&tree) {
                        resvg::render(&tree, at.pre_concat(scale), &mut self.pixmap.as_mut());
                    }
                    return;
                }
                let Ok(image) = image::load_from_memory(&bytes) else { return };
                let rgba = image.to_rgba8();
                let (width, height) = rgba.dimensions();
                let Some(mut pixmap) = Pixmap::new(width, height) else { return };
                // The colors as tiny-skia keeps them: premultiplied by the alpha.
                for (pixel, to) in rgba.pixels().zip(pixmap.data_mut().as_chunks_mut::<4>().0.iter_mut()) {
                    let alpha = u32::from(pixel[3]);
                    to[0] = (u32::from(pixel[0]) * alpha / 255) as u8;
                    to[1] = (u32::from(pixel[1]) * alpha / 255) as u8;
                    to[2] = (u32::from(pixel[2]) * alpha / 255) as u8;
                    to[3] = pixel[3];
                }
                // The pixels of the image are those of the layout, 96 DPI: the page draws them at
                // its own scale, and where its place is.
                let scale = Transform::from_scale(RASTER, RASTER).post_translate(x, y);
                self.pixmap.draw_pixmap(
                    0,
                    0,
                    pixmap.as_ref(),
                    &PixmapPaint { opacity: 1.0, quality: FilterQuality::Bilinear, ..PixmapPaint::default() },
                    scale,
                    None,
                );
            }
        }
    }

    /// The row `row` of the table `table`, its top at `y` of the layout: the background of a
    /// header, the borders and the lines of its cells.
    fn table_row(&mut self, table: usize, row: usize, top: f32) {
        let Some(table) = self.tables.get(table) else { return };
        let Some(layout) = table.rows.get(row) else { return };
        let x = table.x;
        if layout.header {
            self.rect(x, top, table.width, layout.height, LIGHT.bar);
        }
        // The borders of the table and those between its columns.
        self.rect(x, top, 1.0, layout.height, LIGHT.border);
        let mut edge = x;
        for column in &table.columns {
            edge += column.width;
            self.rect(edge - 1.0, top, 1.0, layout.height, LIGHT.border);
        }
        self.rect(x, top + layout.height - 1.0, table.width, 1.0, LIGHT.border);
        if row == 0 {
            self.rect(x, top, table.width, 1.0, LIGHT.border);
        }
        for cell in &layout.cells {
            let mut y = top + cell.padding;
            let Some(para) = self.paras.get(cell.para) else { continue };
            let buffer = shape(para, self.style, self.fonts);
            for run in buffer.layout_runs() {
                let offset = match cell.align {
                    md::Align::Center => (cell.width - 2.0 * cell.padding - run.line_w).max(0.0) / 2.0,
                    md::Align::Right => (cell.width - 2.0 * cell.padding - run.line_w).max(0.0),
                    _ => 0.0,
                };
                self.run(para, &run, cell.x + cell.padding + offset, y - run.line_top);
                y += run.line_height;
            }
        }
    }
}

/// A color `(r, g, b)` of the alpha `alpha` over the pixel at `at` of `data`, both premultiplied:
/// the page is opaque, so what is under stays as the alpha leaves it.
fn blend(data: &mut [u8], at: usize, r: u8, g: u8, b: u8, alpha: u32) {
    let alpha = alpha.min(255);
    let under = 255 - alpha;
    data[at] = (u32::from(r) + u32::from(data[at]) * under / 255).min(255) as u8;
    data[at + 1] = (u32::from(g) + u32::from(data[at + 1]) * under / 255).min(255) as u8;
    data[at + 2] = (u32::from(b) + u32::from(data[at + 2]) * under / 255).min(255) as u8;
    data[at + 3] = 255;
}

// ---------- images ----------

/// How an image of a page is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PictureKind {
    Raster,
    Svg,
}

/// The bytes of the file of the image `path`, if it is one a page shows: a plain file, not too
/// large.
fn read_picture(path: &Path) -> Option<Vec<u8>> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if metadata.len() > PICTURE_SIZE {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    use std::io::Read as _;
    file.take(PICTURE_SIZE).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// The kind of the image `bytes` are, by how they start; SVG only when it refers to no other
/// file, as the preview shows it: drawing it, resvg reads what it refers to, on the network too.
fn picture_kind(bytes: &[u8]) -> PictureKind {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let head = head.trim_start_matches('\u{feff}').trim_start();
    if head.starts_with('<') && head.contains("<svg") && self_contained(head) {
        return PictureKind::Svg;
    }
    PictureKind::Raster
}

/// Whether the SVG `svg` refers to no file and no address.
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

/// A table of Markdown, laid out for the width of the text.
struct Table {
    /// Where its left edge is, from the left of the text.
    x: f32,
    width: f32,
    columns: Vec<Column>,
    rows: Vec<RowLayout>,
}

struct Column {
    width: f32,
}

struct RowLayout {
    height: f32,
    header: bool,
    cells: Vec<Cell>,
}

struct Cell {
    para: usize,
    x: f32,
    width: f32,
    padding: f32,
    align: md::Align,
}

/// What the layout of Markdown works on, as it walks the blocks of the document.
struct Flow<'a> {
    style: &'a PrintStyle,
    fonts: &'a mut FontSystem,
    /// The width and the height of the room of the text.
    width: f32,
    height: f32,
    folder: Option<&'a Path>,
    diagram_error: &'a str,
    paras: &'a mut Vec<Para>,
    tables: &'a mut Vec<Table>,
    pieces: &'a mut Vec<Piece>,
    cancel: &'a Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> PrintStyle {
        PrintStyle::new(None, 13.0, 4)
    }

    fn tall_page() -> PageSetup {
        PageSetup {
            width: 210.0 * MM,
            height: 297.0 * MM,
            left: 15.0 * MM,
            top: 15.0 * MM,
            right: 15.0 * MM,
            bottom: 15.0 * MM,
        }
    }

    #[test]
    fn lines_break_as_the_system_breaks_them() {
        assert_eq!(split_lines("a\nb\r\nc\rd"), ["a", "b", "c", "d"]);
        // The last break of all makes no empty line.
        assert_eq!(split_lines("a\n"), ["a"]);
        assert_eq!(split_lines(""), Vec::<&str>::new());
        assert_eq!(split_lines("\n\n"), ["", ""]);
    }

    #[test]
    fn empty_lines_of_a_document_take_room() {
        // A page with no text still has its lines: they are not room between blocks, which the
        // top of a page has none of.
        let (mut paras, mut pieces) = (Vec::new(), Vec::new());
        let mut fonts = FontSystem::new();
        text_flow("\n\n\n", &style(), &mut fonts, 100.0, &mut paras, &mut pieces, &Cancel::new());
        assert_eq!(pieces.len(), 3);
        assert!(pieces.iter().all(|piece| matches!(piece.kind, PieceKind::Blank)));
    }

    #[test]
    fn only_the_characters_a_page_draws_are_kept() {
        assert_eq!(visible("a\tb"), "a\tb");
        assert_eq!(visible("a\u{0}b\u{7}c"), "abc");
        assert_eq!(visible("a\u{200B}b"), "ab");
    }

    #[test]
    fn an_empty_document_is_a_page_and_so_is_one_line() {
        let layout = PrintLayout::new(&Source::Text(String::new()), style(), tall_page(), &Cancel::new()).unwrap();
        assert_eq!(layout.page_count(), 1);
        assert!(!layout.numbered());
        let one = Source::Text("одна строка".to_owned());
        assert_eq!(PrintLayout::new(&one, style(), tall_page(), &Cancel::new()).unwrap().page_count(), 1);
    }

    #[test]
    fn the_pages_get_their_numbers_only_when_there_are_two() {
        let cancel = Cancel::new();
        let short = PrintLayout::new(&Source::Text("a".to_owned()), style(), tall_page(), &cancel).unwrap();
        assert!(!short.numbered());
        let lines: String = (0..4000).map(|line| format!("line {line}\n")).collect();
        let long = PrintLayout::new(&Source::Text(lines), style(), tall_page(), &cancel).unwrap();
        assert!(long.page_count() > 2, "{}", long.page_count());
        assert!(long.numbered());
    }

    #[test]
    fn a_heading_stays_with_what_it_heads() {
        // A page of two pieces: the heading of two lines goes with its text.
        let rect = |keep| Piece {
            height: 20.0,
            keep,
            kind: PieceKind::Rect { x: 0.0, y: 0.0, width: 10.0, height: 1.0, color: 0 },
        };
        let pieces = vec![Piece::space(10.0), rect(false), rect(true), rect(false)];
        let pages = paginate(pieces, 40.0);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].pieces.len(), 1, "the piece before the heading");
        assert_eq!(pages[1].pieces.len(), 2, "the heading and its text");
    }

    #[test]
    fn a_table_brings_its_header_to_every_page() {
        let row = |row: usize| Piece { height: 10.0, keep: false, kind: PieceKind::TableRow { table: 0, row } };
        let pages = paginate(vec![row(0), row(1), row(2), row(3), row(4), row(5)], 30.0);
        assert_eq!(pages.len(), 3, "a header and two rows on a page");
        for page in &pages {
            assert!(
                matches!(page.pieces[0].kind, PieceKind::TableRow { row: 0, .. }),
                "every page starts with the header"
            );
        }
    }

    #[test]
    fn a_page_keeps_its_room_under_the_text() {
        // 15 millimeters are 42.5 points; a page of A4 is 595 by 842 points.
        assert!((15.0 * MM - 42.52).abs() < 0.01);
        let setup = PageSetup::a4().fit();
        assert!((setup.width - 595.28).abs() < 0.1 && (setup.height - 841.89).abs() < 0.1);
        // A margin of the paper that leaves no room for the number of a page grows to it.
        let tight = PageSetup { bottom: 0.0, ..setup };
        assert!(tight.fit().bottom >= FOOTER_ROOM);
    }

    #[test]
    fn a_cancelled_layout_is_no_layout() {
        let cancel = Cancel::new();
        cancel.stop();
        let source = Source::Text("текст".to_owned());
        assert!(PrintLayout::new(&source, style(), tall_page(), &cancel).is_none());
    }

    #[test]
    fn a_long_word_breaks_by_its_characters() {
        let mut fonts = FontSystem::new();
        let mut buffer = Buffer::new(&mut fonts, Metrics::new(13.0, 18.0));
        buffer.set_wrap(Wrap::WordOrGlyph);
        buffer.set_size(Some(40.0), None);
        buffer.set_text("сплошноесловобезпробелов", &Attrs::new(), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fonts, false);
        let runs: Vec<_> = buffer.layout_runs().collect();
        // A system without fonts measures nothing, and nothing wraps.
        if runs.first().is_some_and(|run| run.line_w > 0.0) {
            assert!(runs.len() > 1, "{}", runs.len());
        }
    }
}

#[cfg(test)]
mod pages {
    use super::*;

    fn style() -> PrintStyle {
        PrintStyle::new(None, 13.0, 4)
    }

    fn tall_page() -> PageSetup {
        PageSetup {
            width: 210.0 * MM,
            height: 297.0 * MM,
            left: 15.0 * MM,
            top: 15.0 * MM,
            right: 15.0 * MM,
            bottom: 15.0 * MM,
        }
    }

    /// A document of every kind of block, drawn on a page of A4: the page is there, white, with
    /// ink on it.
    #[test]
    fn a_page_of_markdown_is_drawn() {
        let markdown = concat!(
            "# План работ\n\nАбзац с **жирным**, `кодом` и [ссылкой](https://migpad.com).\n\n",
            "## Список\n\n- пункт\n- ещё пункт\n  1. номер\n\n> Цитата\n\n",
            "```rust\nfn main() {}\n```\n\n| Кодировка | Описание |\n|---|---|\n| UTF-8 | Юникод |\n\n",
            "---\n\n```mermaid\nflowchart LR\n  A[Начало] --> B[Конец]\n```\n",
        );
        let source = Source::Markdown {
            text: markdown.to_owned(),
            folder: None,
            diagram_error: "The diagram cannot be drawn:".to_owned(),
        };
        let mut layout = PrintLayout::new(&source, style(), tall_page(), &Cancel::new()).unwrap();
        assert_eq!(layout.page_count(), 1);
        let page = layout.render_page(0).unwrap();
        let (width, height) = layout.setup().page_px();
        assert_eq!((page.width(), page.height()), ((width * RASTER).round() as u32, (height * RASTER).round() as u32));
        // Something of the text was drawn: not every pixel is white.
        assert!(page.data().as_chunks::<4>().0.iter().any(|pixel| pixel[..3] != [255, 255, 255]));
        // And it is drawn again from what was kept, as the same page.
        let again = layout.render_page(0).unwrap();
        assert_eq!(page.data(), again.data());
    }

    /// A table wider than the text stays on the page: it shrinks, its text and its cells.
    #[test]
    fn a_table_wider_than_the_text_stays_on_the_page() {
        let markdown = "| Кодировка | Описание |\n|---|---|\n| UTF-8 | Очень длинное описание кодировки, которой нет, и ещё длиннее |\n";
        let source = Source::Markdown {
            text: markdown.to_owned(),
            folder: None,
            diagram_error: "The diagram cannot be drawn:".to_owned(),
        };
        let layout = PrintLayout::new(&source, style(), tall_page(), &Cancel::new()).unwrap();
        assert_eq!(layout.page_count(), 1);
    }

    /// The room of the columns: each its least, the left shared by those that need it.
    #[test]
    fn columns_share_the_room_they_need() {
        assert_eq!(markdown::distribute(&[10.0, 20.0], &[10.0, 80.0], 60.0), [10.0, 50.0]);
        let widths = markdown::distribute(&[20.0, 20.0, 20.0], &[40.0, 40.0, 40.0], 90.0);
        assert_eq!(widths, [30.0, 30.0, 30.0]);
        // A column that needs no more keeps its least, and the rest share the room.
        assert_eq!(markdown::distribute(&[10.0, 10.0], &[10.0, 50.0], 40.0), [10.0, 30.0]);
        // The least width of all when the room is narrower, which the table scales down for.
        assert_eq!(markdown::distribute(&[30.0, 30.0], &[50.0, 50.0], 40.0), [30.0, 30.0]);
    }
}
