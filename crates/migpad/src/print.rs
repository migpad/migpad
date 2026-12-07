//! Printing the document of the active tab: its pages laid out in the background, then printed as
//! each system prints them — the panel of macOS, the dialog of Windows, a PDF for the programs of
//! Linux. The command is File ▸ Print, the notice over the text tells how it goes and can stop it.

use gpui::{AppContext as _, AsyncWindowContext, Context, EntityId, Task, WeakEntity, Window};
use migpad_ui::print::{Cancel, PageSetup, PrintLayout, PrintStyle, Source};

use crate::notices::{Notice, Topic};
use crate::workspace::Workspace;

/// The printing of the window, while it goes.
pub struct PrintJob {
    pub cancel: Cancel,
    /// The task of printing: kept while it runs, which dropping would end.
    pub _task: Task<()>,
}

/// How printing ended.
pub enum Outcome {
    /// Printed, or the user closed the panel without printing: there is nothing to tell.
    Done,
    /// Nothing printed, and why.
    Failed(Notice),
}

/// Prints `source` — a copy of the document `document` of the window — as the system prints it:
/// the pages are laid out in the background, and `cancel` stops them on the way.
pub fn run(
    source: Source,
    style: PrintStyle,
    title: String,
    cancel: Cancel,
    document: EntityId,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<()> {
    cx.spawn_in(window, async move |workspace, cx| {
        let prepared = {
            let (source, style, cancel) = (source.clone(), style.clone(), cancel.clone());
            cx.background_spawn(async move { PrintLayout::new(&source, style, PageSetup::a4(), &cancel) }).await
        };
        if cancel.stopped() {
            // A notice of printing that went was closed by the button that stopped it.
            let _ = workspace.update(cx, |workspace, cx| workspace.print_finished(cx));
            return;
        }
        let Some(layout) = prepared else {
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.print_finished(cx);
                workspace.clear_topic(Topic::Print, cx);
            });
            return;
        };
        // The name of the document: the file of the PDF on Linux, the job of Windows.
        let _ = &title;
        #[cfg(target_os = "macos")]
        let outcome = macos::print(layout, source, style, title.clone(), document, &workspace, cx).await;
        #[cfg(target_os = "windows")]
        let outcome = windows::print(layout, source, style, title, cancel, document, &workspace, cx).await;
        #[cfg(target_os = "linux")]
        let outcome = linux::print(layout, title, document, &workspace, cx).await;
        finish(workspace, document, outcome, cx);
    })
}

/// The printing is over: another can start, and the notice tells how it went.
fn finish(workspace: WeakEntity<Workspace>, document: EntityId, outcome: Outcome, cx: &mut AsyncWindowContext) {
    let _ = workspace.update(cx, |workspace, cx| {
        workspace.print_finished(cx);
        match outcome {
            Outcome::Done => workspace.clear_topic(Topic::Print, cx),
            Outcome::Failed(notice) => workspace.notify_document(document, notice, cx),
        }
    });
}

/// Shows `notice` over the text of `document`, or closes what the notice of printing told.
fn tell(workspace: &WeakEntity<Workspace>, document: EntityId, notice: Option<Notice>, cx: &mut AsyncWindowContext) {
    let _ = workspace.update(cx, |workspace, cx| match notice {
        Some(notice) => workspace.notify_document(document, notice, cx),
        None => workspace.clear_topic(Topic::Print, cx),
    });
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::future::poll_fn;
    use std::ptr;
    use std::task::{Poll, Waker};

    use gpui::{AsyncWindowContext, EntityId, WeakEntity, Window};
    use migpad_ui::print::{Cancel, PageSetup, PrintLayout, PrintStyle, Source};
    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2::{AnyThread as _, DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{NSBitmapImageRep, NSDeviceRGBColorSpace, NSPrintInfo, NSPrintOperation, NSView};
    use objc2_foundation::{NSInteger, NSPoint, NSRange, NSRect, NSSize, NSString};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use tiny_skia::Pixmap;

    use super::{Outcome, tell};
    use crate::notices;
    use crate::workspace::Workspace;

    /// What the view of a page knows: the document, its pages, and the paper they are laid out on.
    /// The paper of the panel may be another one: the pages are laid out anew for it.
    struct State {
        source: Source,
        style: PrintStyle,
        setup: PageSetup,
        layout: PrintLayout,
    }

    define_class!(
        // SAFETY: `NSView` has no requirements of its subclasses, and the view does not implement
        // `Drop`.
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        #[name = "MigPadPrintView"]
        #[ivars = RefCell<State>]
        /// The view of the pages as they are printed: a page of the paper each, drawn where the
        /// print operation asks for one.
        struct PrintView;

        impl PrintView {
            #[unsafe(method(knowsPageRange:))]
            fn knows_page_range(&self, range: *mut NSRange) -> objc2::runtime::Bool {
                let Some(mtm) = MainThreadMarker::new() else { return false.into() };
                let mut state = self.ivars().borrow_mut();
                if let Some(operation) = NSPrintOperation::currentOperation(mtm) {
                    relayout(&mut state, &operation.printInfo());
                }
                let pages = state.layout.page_count();
                // SAFETY: the print operation gives a place for the range of pages.
                unsafe { *range = NSRange { location: 1, length: pages } };
                true.into()
            }

            #[unsafe(method(rectForPage:))]
            fn rect_for_page(&self, _page: NSInteger) -> NSRect {
                let state = self.ivars().borrow();
                NSRect::new(NSPoint::ZERO, NSSize::new(state.setup.width as f64, state.setup.height as f64))
            }

            #[unsafe(method(drawRect:))]
            fn draw_rect(&self, _rect: NSRect) {
                let Some(mtm) = MainThreadMarker::new() else { return };
                let page = NSPrintOperation::currentOperation(mtm).map_or(1, |operation| operation.currentPage());
                let page = usize::try_from(page.max(1) - 1).unwrap_or(0);
                let mut state = self.ivars().borrow_mut();
                let Some(pixmap) = state.layout.render_page(page) else { return };
                let Some(rep) = bitmap(&pixmap) else { return };
                let rect = NSRect::new(NSPoint::ZERO, NSSize::new(state.setup.width as f64, state.setup.height as f64));
                rep.drawInRect(rect);
            }
        }
    );

    /// The pages of a paper the panel chose: laid out anew when the paper changed.
    fn relayout(state: &mut State, info: &NSPrintInfo) {
        let setup = setup_of(info);
        if setup == state.setup {
            return;
        }
        if let Some(layout) = PrintLayout::new(&state.source, state.style.clone(), setup, &Cancel::new()) {
            state.layout = layout;
            state.setup = setup;
        }
    }

    /// The paper and the margins of `info`, as the pages are laid out: the paper — its size
    /// follows the orientation — and what the printer puts ink on.
    fn setup_of(info: &NSPrintInfo) -> PageSetup {
        // The paper as the panel has it: its width and height already follow the orientation.
        let paper = info.paperSize();
        let (width, height) = (paper.width, paper.height);
        let bounds = info.imageablePageBounds();
        let left = bounds.origin.x.max(0.0);
        let bottom = bounds.origin.y.max(0.0);
        let right = (width - bounds.origin.x - bounds.size.width).max(0.0);
        let top = (height - bounds.origin.y - bounds.size.height).max(0.0);
        PageSetup {
            width: width as f32,
            height: height as f32,
            left: left as f32,
            top: top as f32,
            right: right as f32,
            bottom: bottom as f32,
        }
    }

    /// The page `page` as the image the view draws: its pixels, of which the color of each pixel
    /// comes before its alpha, premultiplied — as tiny-skia keeps them and AppKit takes them.
    fn bitmap(page: &Pixmap) -> Option<Retained<NSBitmapImageRep>> {
        let (width, height) = (page.width() as NSInteger, page.height() as NSInteger);
        let mut planes =
            [page.data().as_ptr().cast_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()];
        // SAFETY: the initializer of `NSBitmapImageRep` with the pixels of a page: the planes are
        // those of the page, which lives while it is drawn; it is not planar, and its pixels are
        // four to a point, of 8 bits, in the RGB color space of the device.
        unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                planes.as_mut_ptr(),
                width,
                height,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                width * 4,
                32,
            )
        }
    }

    define_class!(
        // SAFETY: `NSObject` has no requirements of its subclasses, and the delegate does not
        // implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "MigPadPrintDelegate"]
        #[ivars = DelegateState]
        /// What the print operation says to when it is done: whether it printed.
        struct PrintDelegate;

        impl PrintDelegate {
            #[unsafe(method(printOperationDidRun:success:contextInfo:))]
            fn did_run(&self, _operation: &NSPrintOperation, success: bool, _context: *mut std::ffi::c_void) {
                let done = self.ivars().done.clone();
                let mut done = done.borrow_mut();
                done.0 = Some(success);
                if let Some(waker) = done.1.take() {
                    waker.wake();
                }
            }
        }
    );

    struct DelegateState {
        done: std::rc::Rc<RefCell<(Option<bool>, Option<Waker>)>>,
    }

    impl PrintDelegate {
        fn new(mtm: MainThreadMarker, done: std::rc::Rc<RefCell<(Option<bool>, Option<Waker>)>>) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(DelegateState { done });
            // SAFETY: `init` of `NSObject`, which has no other initializer to call.
            unsafe { msg_send![super(this), init] }
        }
    }

    /// A print operation of a window, with its view and its delegate.
    type Running = (usize, Retained<NSPrintOperation>, Retained<PrintView>, Retained<PrintDelegate>);

    thread_local! {
        /// The print operations of the windows, with their views and delegates, which the system
        /// allots while they run — AppKit does not keep them itself — by their numbers.
        static RUNNING: RefCell<Vec<Running>> = const { RefCell::new(Vec::new()) };
        /// The number of the next print operation.
        static NEXT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Lays the pages out for the panel, and shows it as a sheet of the window: the pages are drawn
    /// as the panel asks for them, and its paper may lay them out anew.
    pub async fn print(
        layout: PrintLayout,
        source: Source,
        style: PrintStyle,
        title: String,
        document: EntityId,
        workspace: &WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> Outcome {
        let state = State { source, style, setup: PageSetup::a4().fit(), layout };
        let done = std::rc::Rc::new(RefCell::new((None, None)));
        let started = cx.update(|window, _| start(state, &title, done.clone(), window));
        let Ok(Ok(id)) = started else {
            return Outcome::Failed(notices::print_failed("the print panel did not open"));
        };
        tell(workspace, document, Some(notices::print_printing()), cx);
        // The panel is a sheet: the operation says when it is done.
        poll_fn(|task| {
            let mut done = done.borrow_mut();
            match done.0 {
                Some(_) => Poll::Ready(()),
                None => {
                    done.1 = Some(task.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await;
        // The operation is over: its view, with the pages laid out in it, goes.
        RUNNING.with_borrow_mut(|running| running.retain(|(number, ..)| *number != id));
        Outcome::Done
    }

    /// Shows the print panel of the system over `window`, and starts the operation.
    fn start(
        state: State,
        title: &str,
        done: std::rc::Rc<RefCell<(Option<bool>, Option<Waker>)>>,
        window: &Window,
    ) -> Result<usize, ()> {
        let mtm = MainThreadMarker::new().ok_or(())?;
        let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).map_err(|_| ())?.as_raw() else {
            return Err(());
        };
        // SAFETY: the content view of a window of GPUI, which lives as long as the window.
        let content: &NSView = unsafe { handle.ns_view.cast().as_ref() };
        let ns_window = content.window().ok_or(())?;
        let size = NSSize::new(state.setup.width as f64, state.setup.height as f64);
        let frame = NSRect::new(NSPoint::ZERO, size);
        let view = PrintView::alloc(mtm).set_ivars(RefCell::new(state));
        // SAFETY: the initializer of `NSView`, with a frame it takes.
        let view: Retained<PrintView> = unsafe { msg_send![super(view), initWithFrame: frame] };
        let info = NSPrintInfo::sharedPrintInfo();
        let operation = NSPrintOperation::printOperationWithView_printInfo(&view, &info);
        operation.setJobTitle(Some(&NSString::from_str(title)));
        operation.setShowsPrintPanel(true);
        operation.setShowsProgressPanel(true);
        let delegate = PrintDelegate::new(mtm, done);
        // SAFETY: the selector is the one the delegate answers, with no context to give it.
        unsafe {
            operation.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
                &ns_window,
                Some(&delegate),
                Some(sel!(printOperationDidRun:success:contextInfo:)),
                ptr::null_mut(),
            );
        }
        let id = NEXT.with(|next| {
            let id = next.get();
            next.set(id + 1);
            id
        });
        RUNNING.with_borrow_mut(|running| running.push((id, operation, view, delegate)));
        Ok(id)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use gpui::{AppContext as _, AsyncWindowContext, EntityId, WeakEntity};
    use migpad_ui::print::PrintLayout;

    use super::{Outcome, tell};
    use crate::notices;
    use crate::workspace::Workspace;

    /// The pages as a PDF in the folder of the temporary files, opened by the program of PDFs of
    /// the system: Linux prints with them.
    pub async fn print(
        mut layout: PrintLayout,
        title: String,
        document: EntityId,
        workspace: &WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> Outcome {
        tell(workspace, document, Some(notices::print_printing()), cx);
        let written = cx.background_spawn(async move { write(&mut layout, &title) }).await;
        let path = match written {
            Ok(path) => path,
            Err(reason) => return Outcome::Failed(notices::print_failed(&reason)),
        };
        // The viewer is started where the window is not: one that fails at once is waited for.
        let had = path.clone();
        let opened = cx.background_spawn(async move { open(&had) }).await;
        if opened {
            Outcome::Done
        } else {
            // The file is there to print from: the notice tells where it is.
            Outcome::Failed(notices::print_pdf_saved(&path))
        }
    }

    /// The number of the printing of this copy: each file being written has a name of its own.
    static PRINTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Writes the pages to `<temp>/migpad/<name>.pdf`, which is written over each time. The file
    /// is made beside its name — the name and a number of its own — and moved there when it is
    /// whole: another window may be printing a document of the same name.
    fn write(layout: &mut PrintLayout, title: &str) -> Result<PathBuf, String> {
        let folder = std::env::temp_dir().join("migpad");
        std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
        let name = file_name(title);
        let path = folder.join(format!("{name}.pdf"));
        let number = PRINTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let beside = folder.join(format!(".{name}.{}.{number}.pdf", std::process::id()));
        let file = std::fs::File::create(&beside).map_err(|error| error.to_string())?;
        let mut out = std::io::BufWriter::new(file);
        let written = layout.write_pdf(&mut out, title).and_then(|()| out.flush());
        if let Err(error) = written {
            let _ = std::fs::remove_file(&beside);
            return Err(error.to_string());
        }
        if let Err(error) = std::fs::rename(&beside, &path) {
            let _ = std::fs::remove_file(&beside);
            return Err(error.to_string());
        }
        Ok(path)
    }

    /// The name of a file from the title of a document: letters, digits and a few signs, the rest
    /// as `_`, no longer than fits a file of the system — in bytes, a character whole — and
    /// "document" where nothing is left.
    fn file_name(title: &str) -> String {
        let name: String = title
            .chars()
            .map(|c| if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.') { c } else { '_' })
            .scan(0, |bytes, c| {
                *bytes += c.len_utf8();
                (*bytes <= 120).then_some(c)
            })
            .collect();
        let name = name.trim().trim_matches('.').to_owned();
        if name.is_empty() { "document".to_owned() } else { name }
    }

    /// Opens the PDF in the program of PDFs of the system; tells whether it did. One that fails at
    /// once — there is no program for PDFs — is told by its end; one that stays open is left to
    /// its viewer, which would hold the notice of printing otherwise.
    fn open(path: &Path) -> bool {
        let Ok(mut child) = Command::new("xdg-open").arg(path).spawn() else { return false };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Ok(None) => {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return true;
                }
                Err(_) => return true,
            }
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_name_of_a_pdf_fits_and_has_no_unfit_characters() {
            assert_eq!(file_name("План: печать?"), "План_ печать_");
            assert_eq!(file_name("..."), "document");
            assert_eq!(file_name(""), "document");
            assert_eq!(file_name("план.txt"), "план.txt");
            // The name fits in bytes of the file system, a character whole.
            let long = "я".repeat(400);
            assert_eq!(file_name(&long).chars().count(), 60);
            let mixed = format!("{}a", "я".repeat(60));
            assert_eq!(file_name(&mixed).chars().count(), 60);
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::ffi::c_void;
    use std::ptr;

    use gpui::{AppContext as _, AsyncWindowContext, EntityId, WeakEntity, Window};
    use migpad_ui::print::{Cancel, PageSetup, PrintLayout, PrintStyle, Source};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteDC, GetDeviceCaps, HDC, HORZRES, LOGPIXELSX,
        LOGPIXELSY, SRCCOPY, StretchDIBits, VERTRES,
    };
    use windows_sys::Win32::Storage::Xps::{AbortDoc, DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        PD_ALLPAGES, PD_DISABLEPRINTTOFILE, PD_NOCURRENTPAGE, PD_NOSELECTION, PD_PAGENUMS, PD_RESULT_PRINT,
        PD_RETURNDC, PD_USEDEVMODECOPIESANDCOLLATE, PRINTDLGEXW, PRINTPAGERANGE, PrintDlgExW, START_PAGE_GENERAL,
    };

    use super::{Outcome, tell};
    use crate::notices;
    use crate::workspace::Workspace;

    /// The pages are laid out, the dialog of the system asks for the printer and what to print,
    /// and the pages go to it on a thread of their own, as GDI prints them.
    #[allow(clippy::too_many_arguments)]
    pub async fn print(
        layout: PrintLayout,
        source: Source,
        style: PrintStyle,
        title: String,
        cancel: Cancel,
        document: EntityId,
        workspace: &WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> Outcome {
        let pages = layout.page_count();
        let owner = cx.update(|window, _| window_hwnd(window)).ok().flatten();
        tell(workspace, document, Some(notices::print_printing()), cx);
        let ended =
            cx.background_spawn(async move { print_pages(layout, source, style, title, cancel, pages, owner) }).await;
        match ended {
            Ended::Printed | Ended::Cancelled => Outcome::Done,
            Ended::Failed(reason) => Outcome::Failed(notices::print_failed(&reason)),
        }
    }

    /// How printing ended.
    enum Ended {
        Printed,
        Cancelled,
        Failed(String),
    }

    /// Lays the pages out for the room of the paper the printer has, prints the pages asked for,
    /// and tells how it went.
    fn print_pages(
        mut layout: PrintLayout,
        source: Source,
        style: PrintStyle,
        title: String,
        cancel: Cancel,
        pages: usize,
        owner: Option<isize>,
    ) -> Ended {
        // The dialog of printing is of COM: the thread it runs on asks for it first.
        let _apartment = Apartment::new();
        let chosen = match show_dialog(pages, owner) {
            Ok(chosen) => chosen,
            Err(ended) => return ended,
        };
        let hdc = chosen.hdc;
        let dpi = |index| unsafe { GetDeviceCaps(hdc, index as i32) }.max(1) as f32;
        let area = unsafe { GetDeviceCaps(hdc, HORZRES as i32) }.max(1);
        let height = unsafe { GetDeviceCaps(hdc, VERTRES as i32) }.max(1);
        // The room the printer puts ink on, in points: the page of the layout.
        let setup = PageSetup {
            width: area as f32 * 72.0 / dpi(LOGPIXELSX),
            height: height as f32 * 72.0 / dpi(LOGPIXELSY),
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        };
        if setup.fit() != layout.setup() {
            if cancel.stopped() {
                return Ended::Cancelled;
            }
            let Some(relaid) = PrintLayout::new(&source, style, setup, &cancel) else { return Ended::Cancelled };
            layout = relaid;
        }
        let pages = layout.page_count();
        let first = chosen.first.clamp(1, pages);
        let last = chosen.last.clamp(first, pages);
        print_document(&mut layout, hdc, (area, height), &title, first, last, &cancel)
    }

    /// The printer and the pages chosen in the dialog of the system: from `pages` to `pages`,
    /// from 1.
    struct Chosen {
        hdc: HDC,
        dev_mode: HGLOBAL,
        dev_names: HGLOBAL,
        first: usize,
        last: usize,
    }

    impl Drop for Chosen {
        fn drop(&mut self) {
            // SAFETY: the dialog made the device and its memory, and they are ours now.
            unsafe {
                if !self.hdc.is_null() {
                    DeleteDC(self.hdc);
                }
                if !self.dev_mode.is_null() {
                    GlobalFree(self.dev_mode);
                }
                if !self.dev_names.is_null() {
                    GlobalFree(self.dev_names);
                }
            }
        }
    }

    /// What the dialog of the system starts with: the printer and the paper of the system, and
    /// all the pages to begin with — the range of them fills the Pages choice, which the dialog
    /// itself picks when the user does. There is no selection to print and no current page — the
    /// document prints whole, and the pages are the dialog's to choose — and no printing to a
    /// file, which MigPad does not print to. The General page is the one shown first: `nStartPage`
    /// must be its number, `START_PAGE_GENERAL`, and not the zero the structure is made with —
    /// with zero the dialog fails with `E_INVALIDARG`.
    fn request(pages: u32, owner: Option<isize>, range: &mut [PRINTPAGERANGE]) -> PRINTDLGEXW {
        PRINTDLGEXW {
            lStructSize: std::mem::size_of::<PRINTDLGEXW>() as u32,
            hwndOwner: owner.map_or(ptr::null_mut(), |hwnd| hwnd as HWND),
            Flags: PD_RETURNDC
                | PD_ALLPAGES
                | PD_NOSELECTION
                | PD_NOCURRENTPAGE
                | PD_DISABLEPRINTTOFILE
                | PD_USEDEVMODECOPIESANDCOLLATE,
            nPageRanges: range.len() as u32,
            nMaxPageRanges: range.len() as u32,
            lpPageRanges: range.as_mut_ptr(),
            nMinPage: 1,
            nMaxPage: pages,
            nCopies: 1,
            nStartPage: START_PAGE_GENERAL,
            ..PRINTDLGEXW::default()
        }
    }

    /// The dialog of printing of the system: the printer, the paper, the copies and the pages —
    /// all of them to begin with; nothing if it is cancelled.
    fn show_dialog(pages: usize, owner: Option<isize>) -> Result<Chosen, Ended> {
        let pages = pages.max(1) as u32;
        let mut range = [PRINTPAGERANGE { nFromPage: 1, nToPage: pages }];
        let mut dialog = request(pages, owner, &mut range);
        // SAFETY: the dialog is filled in, with a page range that lives until it closes.
        let result = unsafe { PrintDlgExW(&mut dialog) };
        if result < 0 {
            free(dialog.hDC, dialog.hDevMode, dialog.hDevNames);
            return Err(Ended::Failed(format!("the print dialog failed (0x{:08X})", result as u32)));
        }
        if dialog.dwResultAction != PD_RESULT_PRINT || dialog.hDC.is_null() {
            free(dialog.hDC, dialog.hDevMode, dialog.hDevNames);
            return Err(Ended::Cancelled);
        }
        // All the pages, or those of the range typed in — the one range the dialog holds.
        let (first, last) = if dialog.Flags & PD_PAGENUMS != 0 && dialog.nPageRanges > 0 {
            let range = range[0];
            let first = range.nFromPage.max(1) as usize;
            (first, (range.nToPage as usize).max(first))
        } else {
            (1, pages as usize)
        };
        Ok(Chosen { hdc: dialog.hDC, dev_mode: dialog.hDevMode, dev_names: dialog.hDevNames, first, last })
    }

    fn free(hdc: HDC, dev_mode: HGLOBAL, dev_names: HGLOBAL) {
        // SAFETY: the device and the memory the dialog made, which it gives to us.
        unsafe {
            if !hdc.is_null() {
                DeleteDC(hdc);
            }
            if !dev_mode.is_null() {
                GlobalFree(dev_mode);
            }
            if !dev_names.is_null() {
                GlobalFree(dev_names);
            }
        }
    }

    /// The pages from `first` to `last`, each a bitmap of the room of the printer: the job of the
    /// system starts, a page goes, and it ends; cancelled, the job is abandoned.
    fn print_document(
        layout: &mut PrintLayout,
        hdc: HDC,
        (width, height): (i32, i32),
        title: &str,
        first: usize,
        last: usize,
        cancel: &Cancel,
    ) -> Ended {
        let name = wide(title);
        let document = DOCINFOW {
            cbSize: std::mem::size_of::<DOCINFOW>() as i32,
            lpszDocName: name.as_ptr(),
            ..DOCINFOW::default()
        };
        // SAFETY: the device of the printer, the name of the document until the job ends.
        if unsafe { StartDocW(hdc, &document) } <= 0 {
            return Ended::Failed(last_error());
        }
        for page in first..=last {
            if cancel.stopped() {
                // SAFETY: the job of the printer, which is not printed.
                unsafe { AbortDoc(hdc) };
                return Ended::Cancelled;
            }
            let Some(pixmap) = layout.render_page(page - 1) else {
                // SAFETY: the job of the printer, which is not printed.
                unsafe { AbortDoc(hdc) };
                return Ended::Failed("a page could not be drawn".to_owned());
            };
            let (pixels, info) = bitmap(&pixmap);
            // SAFETY: the page of the job, and the bitmap of the page onto the device.
            unsafe {
                if StartPage(hdc) <= 0 {
                    AbortDoc(hdc);
                    return Ended::Failed(last_error());
                }
                let written = StretchDIBits(
                    hdc,
                    0,
                    0,
                    width,
                    height,
                    0,
                    0,
                    pixmap.width() as i32,
                    pixmap.height() as i32,
                    pixels.as_ptr().cast::<c_void>(),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
                if written <= 0 {
                    AbortDoc(hdc);
                    return Ended::Failed(last_error());
                }
                if EndPage(hdc) <= 0 {
                    AbortDoc(hdc);
                    return Ended::Failed(last_error());
                }
            }
        }
        // SAFETY: the job of the printer is done.
        if unsafe { EndDoc(hdc) } <= 0 {
            return Ended::Failed(last_error());
        }
        Ended::Printed
    }

    /// The pixels of `page` as a bitmap of GDI: 32 bits to a point, blue first, from the top —
    /// and what tells GDI how to take them.
    fn bitmap(page: &tiny_skia::Pixmap) -> (Vec<u8>, BITMAPINFO) {
        let (width, height) = (page.width() as i32, page.height() as i32);
        let mut pixels = Vec::with_capacity(page.data().len());
        for pixel in page.data().as_chunks::<4>().0 {
            // The page is white behind its text, and the pixels are premultiplied: GDI takes
            // them as they are, without alpha.
            pixels.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Upward: the first row of the pixels is the top of the page.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };
        (pixels, info)
    }

    fn last_error() -> String {
        std::io::Error::last_os_error().to_string()
    }

    /// The window of the document, which the dialog of the printer belongs to.
    fn window_hwnd(window: &Window) -> Option<isize> {
        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw() else {
            return None;
        };
        Some(handle.hwnd.get())
    }

    /// The COM of the thread, while the dialog of printing runs on it.
    struct Apartment;

    impl Apartment {
        fn new() -> Option<Apartment> {
            // SAFETY: COM, as the dialog of printing asks for it; S_FALSE — already done — is
            // fine, and it is paired with `CoUninitialize` either way.
            let result = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
            (result >= 0).then_some(Apartment)
        }
    }

    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: the COM of `new`.
            unsafe { CoUninitialize() };
        }
    }

    /// `text` for the functions of Windows that take it: a string that ends with a zero.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The General page first and all the pages: a zero `nStartPage` makes the dialog fail
        /// with `E_INVALIDARG`; the page ranges it asks for are there — one range, the pages
        /// themselves — while the Pages choice is the dialog's to set when the user picks it.
        /// There is no selection, no current page and no printing to a file.
        #[test]
        fn the_dialog_starts_on_the_general_page_with_all_the_pages() {
            let mut ranges = [PRINTPAGERANGE { nFromPage: 1, nToPage: 5 }];
            let dialog = request(5, Some(1), &mut ranges);
            assert_eq!(dialog.lStructSize as usize, std::mem::size_of::<PRINTDLGEXW>());
            assert_eq!(dialog.nStartPage, START_PAGE_GENERAL);
            assert_eq!((dialog.nPageRanges, dialog.nMaxPageRanges), (1, 1));
            assert_eq!(dialog.lpPageRanges, ranges.as_mut_ptr());
            assert_eq!((dialog.nMinPage, dialog.nMaxPage, dialog.nCopies), (1, 5, 1));
            assert_eq!(dialog.dwResultAction, 0);
            let wanted =
                PD_RETURNDC | PD_NOSELECTION | PD_NOCURRENTPAGE | PD_DISABLEPRINTTOFILE | PD_USEDEVMODECOPIESANDCOLLATE;
            assert_eq!(dialog.Flags & wanted, wanted);
            assert_eq!(dialog.Flags & PD_PAGENUMS, 0);
        }
    }
}
