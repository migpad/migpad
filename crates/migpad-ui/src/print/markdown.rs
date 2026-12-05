//! Markdown on the pages of printing: the blocks of the document laid out as the preview lays
//! them out — headings with their lines, paragraphs, code on a background, quotes with their
//! mark, lists with their markers, tables with their borders and the header on every page images
//! and diagrams — the room between them as the preview has it, wrapped to the room of the text.

use std::sync::Arc;

use migpad_core::markdown::{self as md, Align, Block, Inline, Item};

use super::{
    Cell, Column, Flow, FontRole, Para, PictureKind, PictureSource, Piece, PieceKind, RowLayout, Span, Table,
    emit_lines, picture_kind, read_picture, shape, visible,
};
use crate::theme::LIGHT;

/// The room between two blocks, as the preview has it.
const GAP: f32 = 14.0;
/// The room between the blocks of a quote, and between the items of a list.
const QUOTE_GAP: f32 = 10.0;
const ITEM_GAP: f32 = 4.0;
/// The room of the text of a cell of a table, on each side and above and below.
const CELL_PADDING: f32 = 12.0;
const CELL_VERTICAL: f32 = 6.0;
/// The room of the marker of an item, and between it and the text of the item.
const MARKER: f32 = 22.0;
const MARKER_GAP: f32 = 6.0;
/// The room of the text of a block of code on each side.
const CODE_PADDING: f32 = 12.0;

/// The Markdown `text` on the pages of `flow`.
pub(super) fn flow(flow: &mut Flow, text: &str) -> bool {
    // What cannot be parsed shows as nothing rather than ending the program.
    let parsed = std::panic::catch_unwind(|| md::parse(text)).unwrap_or_default();
    blocks(flow, &parsed, 0.0, 0, false, None, GAP);
    !flow.cancel.stopped()
}

/// The blocks of a quote or of an item of a list, one under another with `gap` of room between.
fn blocks(flow: &mut Flow, blocks: &[Block], indent: f32, depth: usize, muted: bool, quote: Option<f32>, gap: f32) {
    let mut first = true;
    for one in blocks {
        if flow.cancel.stopped() {
            return;
        }
        if !first {
            flow.pieces.push(Piece::space(gap));
        }
        first = false;
        block(flow, one, indent, depth, muted, quote);
    }
}

fn block(flow: &mut Flow, block: &Block, indent: f32, depth: usize, muted: bool, quote: Option<f32>) {
    match block {
        Block::Heading { level, content } => heading(flow, *level, content, indent, muted, quote),
        Block::Paragraph(content) => paragraph(flow, content, indent, muted, quote),
        Block::Code { code, .. } => code_block(flow, code, indent, muted, quote, None),
        Block::Html(html) => code_block(flow, html, indent, muted, quote, None),
        Block::Mermaid(source) => mermaid(flow, source, indent, muted, quote),
        Block::Quote(quoted) => {
            let inner = indent + 14.0;
            blocks(flow, quoted, inner, depth, true, Some(indent), QUOTE_GAP);
        }
        Block::List { start, items } => list(flow, *start, items, indent, depth, muted, quote),
        Block::Table { columns, header, rows } => table(flow, columns, header, rows, indent, muted, quote),
        Block::Rule => {
            flow.pieces.push(Piece::space(6.0));
            let width = flow.width - indent;
            let kind = PieceKind::Rect { x: indent, y: 0.0, width, height: 2.0, color: LIGHT.border };
            flow.pieces.push(Piece { height: 2.0, keep: true, kind });
            flow.pieces.push(Piece::space(6.0));
        }
    }
}

/// A heading: larger than the text, bold, with a line under the first two levels; it goes with
/// what it heads.
fn heading(flow: &mut Flow, level: u8, content: &[Inline], indent: f32, muted: bool, quote: Option<f32>) {
    let scale = match level {
        1 => 2.0,
        2 => 1.5,
        3 => 1.25,
        4 => 1.0,
        5 => 0.875,
        _ => 0.85,
    };
    let size = flow.style.text_size() * scale;
    let line_height = size * 1.25;
    let color = if muted || level == 6 { LIGHT.text_muted } else { LIGHT.text };
    flow.pieces.push(Piece::space(if level <= 2 { 10.0 } else { 6.0 }));
    let start = flow.pieces.len();
    if let Some(para) = inlines_para(content, size, line_height, color, true) {
        let at = flow.paras.len();
        flow.paras.push(para);
        emit_lines(flow.fonts, flow.paras, at, flow.width - indent, indent, flow.style, quote, flow.pieces);
    }
    if level <= 2 {
        let width = flow.width - indent;
        let kind = PieceKind::Rect { x: indent, y: 0.0, width, height: 1.0, color: LIGHT.border };
        flow.pieces.push(Piece { height: 1.0, keep: true, kind });
        flow.pieces.push(Piece::space(6.0));
    }
    // The heading stays with the first line of what follows it.
    for piece in &mut flow.pieces[start..] {
        if !piece.is_space() {
            piece.keep = true;
        }
    }
}

/// A paragraph: its text, and its images among it — each on its own line, as the preview shows
/// them.
fn paragraph(flow: &mut Flow, content: &[Inline], indent: f32, muted: bool, quote: Option<f32>) {
    let size = flow.style.text_size();
    let line_height = size * 1.5;
    let color = if muted { LIGHT.text_muted } else { LIGHT.text };
    let mut start = 0;
    let mut parts = 0;
    let emit = |flow: &mut Flow, content: &[Inline], parts: &mut usize| {
        if content.is_empty() {
            return;
        }
        if *parts > 0 {
            flow.pieces.push(Piece::space(4.0));
        }
        *parts += 1;
        let Some(para) = inlines_para(content, size, line_height, color, false) else {
            return;
        };
        let at = flow.paras.len();
        flow.paras.push(para);
        emit_lines(flow.fonts, flow.paras, at, flow.width - indent, indent, flow.style, quote, flow.pieces);
    };
    for (index, inline) in content.iter().enumerate() {
        if let Inline::Image { url, alt, .. } = inline {
            emit(flow, &content[start..index], &mut parts);
            picture(flow, url, alt, indent);
            start = index + 1;
        }
    }
    emit(flow, &content[start..], &mut parts);
}

/// The paragraphs of the inlines of a heading or a cell: the text, the images as the text for
/// them; `strong` makes all of it bold.
fn inlines_para(content: &[Inline], size: f32, line_height: f32, color: u32, strong: bool) -> Option<Para> {
    let mut text = String::new();
    let mut spans: Vec<Span> = Vec::new();
    for inline in content {
        match inline {
            Inline::Text(part) => {
                let offset = text.len();
                text.push_str(&part.text);
                for run in &part.runs {
                    let range = offset + run.range.start..offset + run.range.end;
                    let style = run.style;
                    spans.push(Span {
                        range,
                        strong: style.strong || strong,
                        italic: style.emphasis,
                        code: style.code,
                        link: style.link,
                        strikethrough: style.strikethrough,
                    });
                }
            }
            Inline::Image { url, alt, .. } => {
                let label = format!("[{}]", if alt.is_empty() { url } else { alt });
                let start = text.len();
                text.push_str(&label);
                spans.push(Span { range: start..text.len(), strong, ..Span::default() });
            }
        }
    }
    if text.is_empty() {
        return None;
    }
    Some(Para { text, spans, font: FontRole::Prose, size, line_height, color, width: None, quote: None })
}

/// A block of code, or HTML, as it is written: on a background of its own, in the monospace font
/// of the editor; `error` under it, where a diagram cannot be drawn.
fn code_block(flow: &mut Flow, code: &str, indent: f32, muted: bool, quote: Option<f32>, error: Option<&str>) {
    let size = flow.style.text_size() * 0.9;
    let line_height = size * 1.45;
    let color = if muted { LIGHT.text_muted } else { LIGHT.text };
    let width = flow.width - indent;
    let background = LIGHT.editor.gutter;
    let code = code.strip_suffix('\n').unwrap_or(code);
    // The band above the code keeps with the first line of it: a heading does not end the page
    // with a grey strip.
    flow.pieces.push(Piece {
        height: CODE_PADDING,
        keep: true,
        kind: PieceKind::Rect { x: indent, y: 0.0, width, height: CODE_PADDING, color: background },
    });
    for line in code.split('\n') {
        if flow.cancel.stopped() {
            return;
        }
        let line = visible(line);
        let para = (!line.is_empty()).then(|| Para::plain(line, FontRole::Mono, size, line_height, color));
        let Some(para) = para else {
            flow.pieces.push(Piece {
                height: line_height,
                keep: false,
                kind: PieceKind::Rect { x: indent, y: 0.0, width, height: line_height, color: background },
            });
            continue;
        };
        let at = flow.paras.len();
        flow.paras.push(para);
        flow.paras[at].width = Some(width - 2.0 * CODE_PADDING);
        flow.paras[at].quote = quote;
        let buffer = shape(&flow.paras[at], flow.style, flow.fonts);
        let mut lines = 0;
        for (line, _) in buffer.layout_runs().enumerate() {
            lines += 1;
            let background = Some((indent, width, background));
            let kind = PieceKind::Line { para: at, line, x: indent + CODE_PADDING, background };
            flow.pieces.push(Piece { height: line_height, keep: false, kind });
        }
        if lines == 0 {
            flow.pieces.push(Piece {
                height: line_height,
                keep: false,
                kind: PieceKind::Rect { x: indent, y: 0.0, width, height: line_height, color: background },
            });
        }
    }
    if let Some(error) = error {
        let para = Para::plain(error.to_owned(), FontRole::Mono, size, line_height, LIGHT.error_edge);
        let at = flow.paras.len();
        flow.paras.push(para);
        flow.paras[at].width = Some(width - 2.0 * CODE_PADDING);
        flow.paras[at].quote = quote;
        let buffer = shape(&flow.paras[at], flow.style, flow.fonts);
        let mut lines = 0;
        for (line, _) in buffer.layout_runs().enumerate() {
            lines += 1;
            let background = Some((indent, width, background));
            let kind = PieceKind::Line { para: at, line, x: indent + CODE_PADDING, background };
            flow.pieces.push(Piece { height: line_height, keep: false, kind });
        }
        if lines == 0 {
            flow.pieces.push(Piece {
                height: line_height,
                keep: false,
                kind: PieceKind::Rect { x: indent, y: 0.0, width, height: line_height, color: background },
            });
        }
    }
    // The band under the code keeps with what the block is followed by: it does not open a page
    // alone.
    flow.pieces.push(Piece {
        height: CODE_PADDING,
        keep: true,
        kind: PieceKind::Rect { x: indent, y: 0.0, width, height: CODE_PADDING, color: background },
    });
}

/// A Mermaid diagram: its SVG drawn at the width of the text; what is wrong with it shows as the
/// code of it and the words of the program that draws them.
fn mermaid(flow: &mut Flow, source: &str, indent: f32, muted: bool, quote: Option<f32>) {
    match std::panic::catch_unwind(|| md::mermaid::render(source, false)) {
        Ok(Ok(svg)) => picture_svg(flow, Arc::from(svg.text), svg.width, svg.height, indent),
        Ok(Err(error)) => {
            let error = format!("{} {error}", flow.diagram_error);
            code_block(flow, source, indent, muted, quote, Some(&error));
        }
        Err(_) => {
            let error = format!("{} merman stopped", flow.diagram_error);
            code_block(flow, source, indent, muted, quote, Some(&error));
        }
    }
}

/// A list: its items with the markers of their kind — a box of a task, a number, a bullet by the
/// depth — and their text under them.
fn list(
    flow: &mut Flow,
    start: Option<u64>,
    items: &[Item],
    indent: f32,
    depth: usize,
    muted: bool,
    quote: Option<f32>,
) {
    for (index, item) in items.iter().enumerate() {
        if flow.cancel.stopped() {
            return;
        }
        if index > 0 {
            flow.pieces.push(Piece::space(ITEM_GAP));
        }
        let number = start.map(|start| start + index as u64);
        marker(flow, item, number, indent, depth, muted, quote);
        let inner = indent + MARKER + MARKER_GAP;
        let mut first = true;
        for one in &item.blocks {
            if !first {
                flow.pieces.push(Piece::space(ITEM_GAP));
            }
            first = false;
            block(flow, one, inner, depth + 1, muted, quote);
        }
    }
}

/// The marker of an item: a box of a task, done or not, its number, or a bullet by the depth,
/// right against the text of the item.
fn marker(
    flow: &mut Flow,
    item: &Item,
    number: Option<u64>,
    indent: f32,
    depth: usize,
    muted: bool,
    quote: Option<f32>,
) {
    let text = match (item.checked, number) {
        (Some(true), _) => "☑".to_owned(),
        (Some(false), _) => "☐".to_owned(),
        (None, Some(number)) => format!("{number}."),
        (None, None) => ["•", "◦", "▪"][depth % 3].to_owned(),
    };
    let size = flow.style.text_size();
    let color = if muted { LIGHT.text_muted } else { LIGHT.text };
    let para = Para::plain(text, FontRole::Prose, size, size * 1.5, color);
    let at = flow.paras.len();
    flow.paras.push(para);
    flow.paras[at].quote = quote;
    let buffer = shape(&flow.paras[at], flow.style, flow.fonts);
    let x = buffer.layout_runs().next().map_or(indent + MARKER, |run| indent + MARKER - run.line_w);
    let kind = PieceKind::Line { para: at, line: 0, x, background: None };
    // No room of its own: it goes on the first line of the item, and with it to another page.
    flow.pieces.push(Piece { height: 0.0, keep: true, kind });
}

// ---------- tables ----------

/// A table: its columns as wide as their text on one line if the text has the room, else no
/// narrower than their widest word, the room shared by those that need it — as the preview lays
/// tables out; narrower than its least, the table and its text shrink to the room of the text.
fn table(
    flow: &mut Flow,
    columns: &[Align],
    header: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    indent: f32,
    muted: bool,
    quote: Option<f32>,
) {
    let count = columns.len().max(1);
    let room = flow.width - indent;
    let color = if muted { LIGHT.text_muted } else { LIGHT.text };
    // Narrower than its least width, the table shrinks whole: its text and the room of its cells.
    let mut scale = 1.0;
    for _ in 0..8 {
        let (least, _) = measure_table(flow, header, rows, count, scale, color);
        let total: f32 = least.iter().map(|width| width + 2.0 * CELL_PADDING * scale + 2.0).sum();
        if total <= room {
            break;
        }
        scale *= (room / total).min(0.99);
    }
    let size = flow.style.text_size() * scale;
    let padding = CELL_PADDING * scale;
    let vertical = CELL_VERTICAL * scale;
    let (least, most) = measure_table(flow, header, rows, count, scale, color);
    let least: Vec<f32> = least.into_iter().map(|width| width + 2.0 * padding + 2.0).collect();
    let most: Vec<f32> =
        most.into_iter().zip(&least).map(|(most, least)| (most + 2.0 * padding + 2.0).max(*least)).collect();
    let total_most: f32 = most.iter().sum();
    let widths = distribute(&least, &most, room.min(total_most));
    let mut rows_layout = Vec::with_capacity(rows.len() + 1);
    for (index, content) in std::iter::once(header).chain(rows.iter().map(Vec::as_slice)).enumerate() {
        if flow.cancel.stopped() {
            return;
        }
        let is_header = index == 0;
        let mut cells = Vec::with_capacity(count);
        let mut x = indent;
        let mut height: f32 = 0.0;
        for (column, &width) in widths.iter().enumerate() {
            let empty: &[Inline] = &[];
            let content = content.get(column).map_or(empty, Vec::as_slice);
            let para = cell_para(content, size, color, is_header);
            let at = flow.paras.len();
            flow.paras.push(para);
            flow.paras[at].width = Some((width - 2.0 * padding).max(1.0));
            flow.paras[at].quote = quote;
            let buffer = shape(&flow.paras[at], flow.style, flow.fonts);
            let text: f32 = buffer.layout_runs().map(|run| run.line_height).sum();
            height = height.max(text + 2.0 * vertical);
            let align = columns.get(column).copied().unwrap_or(Align::Default);
            cells.push(Cell { para: at, x, width, padding, vertical, align });
            x += width;
        }
        rows_layout.push(RowLayout { height, header: is_header, cells });
    }
    let table = flow.tables.len();
    flow.tables.push(Table {
        x: indent,
        width: widths.iter().sum(),
        columns: widths.iter().map(|width| Column { width: *width }).collect(),
        rows: rows_layout,
    });
    let rows = flow.tables[table].rows.len();
    for row in 0..rows {
        let height = flow.tables[table].rows[row].height;
        let kind = PieceKind::TableRow { table, row };
        flow.pieces.push(Piece { height, keep: false, kind });
    }
}

/// The least and the most width of each column — its widest word, its lines unwrapped — at the
/// scale `scale` of the table.
fn measure_table(
    flow: &mut Flow,
    header: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    count: usize,
    scale: f32,
    color: u32,
) -> (Vec<f32>, Vec<f32>) {
    let size = flow.style.text_size() * scale;
    let mut least: Vec<f32> = vec![0.0; count];
    let mut most: Vec<f32> = vec![0.0; count];
    for (index, content) in std::iter::once(header).chain(rows.iter().map(Vec::as_slice)).enumerate() {
        let is_header = index == 0;
        for (column, width) in least.iter_mut().enumerate().take(count) {
            let empty: &[Inline] = &[];
            let content = content.get(column).map_or(empty, Vec::as_slice);
            let para = cell_para(content, size, color, is_header);
            let buffer = shape(&para, flow.style, flow.fonts);
            for run in buffer.layout_runs() {
                *width = (*width).max(widest_word(&run));
                most[column] = most[column].max(run.line_w);
            }
        }
    }
    (least, most)
}

/// The widths of the columns: each at least its least width, the room left shared by those that
/// need it, those that need less keeping what they have — as the flex of the preview does.
pub(super) fn distribute(least: &[f32], most: &[f32], room: f32) -> Vec<f32> {
    let mut widths = least.to_vec();
    let total_least: f32 = least.iter().sum();
    if room <= total_least {
        return widths;
    }
    let mut left = room - total_least;
    let mut open: Vec<usize> = (0..least.len()).filter(|&column| most[column] > least[column]).collect();
    while left > 0.001 && !open.is_empty() {
        let share = left / open.len() as f32;
        let mut given = 0.0;
        open.retain(|&column| {
            let cap = most[column] - widths[column];
            let add = share.min(cap).max(0.0);
            widths[column] += add;
            given += add;
            cap - add > 0.01
        });
        if given <= 0.001 {
            break;
        }
        left -= given;
    }
    widths
}

/// The paragraph of a cell: the text of its inlines, bold in a header.
fn cell_para(content: &[Inline], size: f32, color: u32, header: bool) -> Para {
    let mut text = String::new();
    let mut spans: Vec<Span> = Vec::new();
    for inline in content {
        match inline {
            Inline::Text(part) => {
                let offset = text.len();
                text.push_str(&part.text);
                for run in &part.runs {
                    let style = run.style;
                    spans.push(Span {
                        range: offset + run.range.start..offset + run.range.end,
                        strong: style.strong || header,
                        italic: style.emphasis,
                        code: style.code,
                        link: style.link,
                        strikethrough: style.strikethrough,
                    });
                }
            }
            Inline::Image { url, alt, .. } => {
                let label = format!("[{}]", if alt.is_empty() { url } else { alt });
                let start = text.len();
                text.push_str(&label);
                spans.push(Span { range: start..text.len(), strong: header, ..Span::default() });
            }
        }
    }
    if spans.is_empty() {
        spans.push(Span { range: 0..0, ..Span::default() });
    }
    Para { text, spans, font: FontRole::Prose, size, line_height: size * 1.5, color, width: None, quote: None }
}

/// The widest word of `run`: a line breaks before a word after a space, and around the characters
/// of Chinese, Japanese and Korean.
fn widest_word(run: &cosmic_text::LayoutRun) -> f32 {
    let mut breaks = Vec::new();
    let mut previous = '\0';
    for (at, c) in run.text.char_indices() {
        if at > 0 && ((previous == ' ' && c != ' ') || wide(c) || wide(previous)) {
            breaks.push(at);
        }
        previous = c;
    }
    let mut words = vec![0.0f32; breaks.len() + 1];
    for glyph in run.glyphs {
        let at = breaks.partition_point(|&at| at <= glyph.start);
        words[at] += glyph.w;
    }
    words.into_iter().fold(0.0, f32::max)
}

/// Whether `c` is of the scripts that break between any two characters: Chinese, Japanese, Korean.
fn wide(c: char) -> bool {
    matches!(c,
        '\u{1100}'..='\u{11FF}' | '\u{2E80}'..='\u{A4CF}' | '\u{AC00}'..='\u{D7AF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FE30}'..='\u{FE4F}' | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFD}')
}

// ---------- images ----------

/// An image of the text, from the file of its URL; one the page cannot show is its text.
fn picture(flow: &mut Flow, url: &str, alt: &str, indent: f32) {
    let label = if alt.is_empty() { url } else { alt };
    let Some(path) = md::local_file(url, flow.folder) else { return caption(flow, label, indent) };
    let Some(bytes) = read_picture(&path) else { return caption(flow, label, indent) };
    let size = match picture_kind(&bytes) {
        PictureKind::Svg => usvg::Tree::from_data(&bytes, &super::svg_options())
            .ok()
            .map(|tree| (tree.size().width(), tree.size().height())),
        PictureKind::Raster => image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()
            .and_then(|reader| reader.into_dimensions().ok())
            .map(|(width, height)| (width as f32, height as f32)),
    };
    let Some((width, height)) = size.filter(|(width, height)| *width > 0.0 && *height > 0.0) else {
        return caption(flow, label, indent);
    };
    picture_at(flow, PictureSource::File(path), width, height, indent);
}

/// A diagram, its SVG and the size it was drawn at.
fn picture_svg(flow: &mut Flow, svg: Arc<str>, width: f32, height: f32, indent: f32) {
    picture_at(flow, PictureSource::Svg(svg), width, height, indent);
}

/// The image or the diagram, as wide as the text allows it and no larger than it is, no taller
/// than a page, and centered.
fn picture_at(flow: &mut Flow, source: PictureSource, width: f32, height: f32, indent: f32) {
    let room = flow.width - indent;
    let (mut width, mut height) = (width, height);
    if width > room {
        height *= room / width;
        width = room;
    }
    if height > flow.height {
        let fit = flow.height / height;
        width *= fit;
        height *= fit;
    }
    let x = indent + (room - width) / 2.0;
    let kind = PieceKind::Picture { x, width, height, source };
    flow.pieces.push(Piece { height, keep: false, kind });
}

/// The text for an image a page cannot draw, as the preview shows it.
fn caption(flow: &mut Flow, label: &str, indent: f32) {
    let size = flow.style.text_size();
    let para = Para::plain(format!("[{label}]"), FontRole::Prose, size, size * 1.5, LIGHT.text_muted);
    let at = flow.paras.len();
    flow.paras.push(para);
    emit_lines(flow.fonts, flow.paras, at, flow.width - indent, indent, flow.style, None, flow.pieces);
}
