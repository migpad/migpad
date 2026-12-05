//! A document as a PDF file: a page of the paper for each page drawn, its pixels as an image of
//! DeviceRGB, 8 bits to a sample, compressed with FlateDecode — the way Linux prints, and what the
//! panel of macOS saves as "Save as PDF". The pages are drawn as they are written, one at a time.

use std::io::{self, Write};
use std::sync::Arc;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use tiny_skia::Pixmap;

/// Writes `pages` pages of the size `size` in points — width and height — as a PDF of the title
/// `title` to `out`; `page` draws the page at an index, from zero.
pub fn write(
    out: &mut impl Write,
    pages: usize,
    size: (f32, f32),
    title: &str,
    mut page: impl FnMut(usize) -> Option<Arc<Pixmap>>,
) -> io::Result<()> {
    let mut pdf = Pdf { out, offsets: Vec::new(), title: title.to_owned(), written: 0 };
    pdf.start(pages)?;
    for index in 0..pages {
        let (width, height) = size;
        let image = page(index).ok_or_else(|| io::Error::other("a page that cannot be drawn"))?;
        pdf.page(&image, width, height)?;
    }
    pdf.finish(pages)
}

/// A PDF being written: what it needs to finish it — where each object starts — and how many bytes
/// went to the file, which a PDF counts its offsets from.
struct Pdf<'a, W: Write> {
    out: &'a mut W,
    offsets: Vec<usize>,
    title: String,
    written: usize,
}

impl<W: Write> Pdf<'_, W> {
    /// The header, and the two objects that name the pages — they come first, as a PDF numbers
    /// them.
    fn start(&mut self, pages: usize) -> io::Result<()> {
        // The second line tells a file that it is not of text.
        self.write(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n")?;
        self.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        let kids: Vec<String> = (0..pages).map(|index| format!("{} 0 R", 3 + 3 * index)).collect();
        let pages_body = format!("<< /Type /Pages /Kids [{}] /Count {pages} >>", kids.join(" "));
        self.object(2, pages_body.as_bytes())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.written += bytes.len();
        Ok(())
    }

    /// Writes `object` — its number counted from 1 — and keeps where it starts.
    fn object(&mut self, number: usize, body: &[u8]) -> io::Result<()> {
        if number != self.offsets.len() + 1 {
            return Err(io::Error::other("objects out of order"));
        }
        self.offsets.push(self.written);
        self.write(format!("{number} 0 obj\n").as_bytes())?;
        self.write(body)?;
        self.write(b"\nendobj\n")
    }

    fn next(&self) -> usize {
        self.offsets.len() + 1
    }

    /// The page `image` of the size `width` and `height` in points: its pixels as an image of
    /// DeviceRGB, and what draws the image over the page.
    fn page(&mut self, image: &Pixmap, width: f32, height: f32) -> io::Result<()> {
        let (page, contents, picture) = (self.next(), self.next() + 1, self.next() + 2);
        let page_body = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << /XObject << /Im0 {picture} 0 R >> >> /Contents {contents} 0 R >>"
        );
        self.object(page, page_body.as_bytes())?;
        let stream = format!("q\n{width} 0 0 {height} 0 0 cm\n/Im0 Do\nQ\n");
        let contents_body = format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len());
        self.object(contents, contents_body.as_bytes())?;
        let pixels = rgb(image);
        let mut compressed = Vec::new();
        let mut encoder = ZlibEncoder::new(&mut compressed, Compression::new(6));
        encoder.write_all(&pixels)?;
        encoder.finish()?;
        let image_body = format!(
            "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            image.width(),
            image.height(),
            compressed.len()
        );
        let mut body = image_body.into_bytes();
        body.extend_from_slice(&compressed);
        body.extend_from_slice(b"\nendstream");
        self.object(picture, &body)?;
        Ok(())
    }

    /// Finishes the PDF: the title, the table of what is where, and the end.
    fn finish(mut self, _pages: usize) -> io::Result<()> {
        let info = self.next();
        let title = pdf_text(&self.title);
        self.object(info, format!("<< /Title {title} /Producer (MigPad) >>").as_bytes())?;
        let count = self.offsets.len() + 1;
        let xref = self.written;
        let mut table = String::from("xref\n");
        table.push_str(&format!("0 {count}\n0000000000 65535 f \n"));
        for offset in &self.offsets {
            table.push_str(&format!("{offset:010} 00000 n \n"));
        }
        table.push_str(&format!(
            "trailer\n<< /Size {count} /Root 1 0 R /Info {info} 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        ));
        self.write(table.as_bytes())
    }
}

/// The pixels of `image` as RGB: over white, where a pixel is not yet white itself.
fn rgb(image: &Pixmap) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(image.data().len() / 4 * 3);
    for pixel in image.data().as_chunks::<4>().0 {
        // tiny-skia keeps the colors premultiplied by the alpha: over white they are as the alpha
        // leaves them.
        let alpha = u32::from(pixel[3]);
        let over = |channel: u8| ((u32::from(channel) * 255 + 255 * (255 - alpha)) / 255) as u8;
        rgb.extend_from_slice(&[over(pixel[0]), over(pixel[1]), over(pixel[2])]);
    }
    rgb
}

/// `text` as a string of PDF: the characters of text out of ASCII as UTF-16, which it tells by
/// the byte order mark, in the hexadecimal form.
fn pdf_text(text: &str) -> String {
    if text.is_ascii() && !text.contains(['(', ')', '\\']) {
        return format!("({text})");
    }
    let mut hex = String::from("<FEFF");
    for unit in text.encode_utf16() {
        hex.push_str(&format!("{unit:04X}"));
    }
    hex.push('>');
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page of one color.
    fn pixmap(width: u32, height: u32, color: [u8; 4]) -> Arc<Pixmap> {
        let mut pixmap = Pixmap::new(width, height).unwrap();
        for pixel in pixmap.data_mut().as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&color);
        }
        Arc::new(pixmap)
    }

    #[test]
    fn a_pdf_has_a_page_for_each_and_its_objects_where_it_says() {
        let mut pdf = Vec::new();
        let white = pixmap(4, 3, [255, 255, 255, 255]);
        write(&mut pdf, 2, (595.28, 841.89), "план", |_| Some(white.clone())).unwrap();
        let text = |part: &[u8]| String::from_utf8_lossy(part).into_owned();
        // The objects are where the table says, in bytes of the file.
        assert!(pdf.starts_with(b"%PDF-1.4\n"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        let find = |needle: &[u8]| pdf.windows(needle.len()).rposition(|window| window == needle).unwrap();
        assert!(text(&pdf[..]).contains("/Count 2"));
        assert!(text(&pdf[..]).contains("/MediaBox [0 0 595.28 841.89]"));
        let start = find(b"startxref\n") + "startxref\n".len();
        let xref: usize = text(&pdf[start..]).lines().next().unwrap().trim().parse().unwrap();
        assert!(pdf[xref..].starts_with(b"xref\n"), "the table at {xref}");
        let entries: Vec<&[u8]> = pdf[xref..]
            .split(|byte| *byte == b'\n')
            .skip(3)
            .take_while(|line| line.len() > 18 && line[17] == b'n')
            .collect();
        assert_eq!(entries.len(), 9, "a catalog, the pages, two pages of three objects and the title");
        for (number, entry) in entries.iter().enumerate() {
            let offset: usize = text(&entry[..10]).trim().parse().unwrap();
            assert!(
                pdf[offset..].starts_with(format!("{} 0 obj", number + 1).as_bytes()),
                "object {} at {offset}",
                number + 1
            );
        }
        // The title is UTF-16.
        assert!(text(&pdf[..]).contains("<FEFF"));
        assert!(text(&pdf[..]).contains("Title"));
        // The stream of the image is compressed, and the pixels are its size.
        assert!(text(&pdf[..]).contains("/Width 4 /Height 3"));
    }

    #[test]
    fn pixels_go_over_white() {
        let image = pixmap(2, 1, [0, 0, 0, 255]);
        assert_eq!(rgb(&image), [0, 0, 0, 0, 0, 0]);
        let half = pixmap(1, 1, [128, 0, 0, 128]);
        // Premultiplied: what the alpha leaves is added to the white behind it.
        assert_eq!(rgb(&half), [255, 127, 127]);
    }

    #[test]
    fn a_title_is_a_string_or_utf16() {
        assert_eq!(pdf_text("plan"), "(plan)");
        assert_eq!(pdf_text("a (b)"), "<FEFF00610020002800620029>");
        assert_eq!(pdf_text("план"), "<FEFF043F043B0430043D>");
    }
}
