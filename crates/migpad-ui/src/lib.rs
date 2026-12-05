//! MigPad interface elements: controls, theme, the menu bar for Windows and Linux,
//! context menus and notification bars.

pub mod button;
pub mod checkbox;
pub mod context_menu;
pub mod dropdown;
pub mod markdown;
mod menu;
pub mod menu_bar;
pub mod notification;
pub mod print;
pub mod segmented;
pub mod status_bar;
pub mod tab_bar;
pub mod text_field;
pub mod theme;
pub mod tooltip;

use gpui::{Pixels, px};

pub use button::Button;
pub use checkbox::Checkbox;
pub use context_menu::ContextMenu;
pub use dropdown::Dropdown;
pub use markdown::MarkdownPreview;
pub use menu::{ItemSpec, action_at, menu_height};
pub use menu_bar::MenuBar;
pub use segmented::Segmented;
pub use status_bar::StatusBar;
pub use tab_bar::{DraggedTab, TabBar, TabInfo, drop_position, on_tab_drag_end, show_tab_drop, take_dragged_tab};
pub use text_field::TextField;
pub use theme::{Theme, ThemeMode, theme};
pub use tooltip::Tooltip;

/// The size of the text of the interface, as the controls of the system have it: 9 points of
/// Segoe UI on Windows, 13 of the system font on macOS and Linux.
pub fn text_size() -> Pixels {
    if cfg!(target_os = "windows") { px(12.) } else { px(13.) }
}
