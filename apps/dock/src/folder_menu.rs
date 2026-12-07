//! The shortcuts folder's menu: the folder's most recent items as a native
//! Windows menu, with a submenu for each folder inside, like a Windows 10
//! taskbar toolbar. Each submenu is listed only when it opens, so nesting
//! costs nothing; names and icons come from the shell, as in Explorer.
//!
//! Rows are owner-drawn with large icons and text bigger than the system
//! menu font — a standard menu item cannot ask for either — unless a
//! screen reader or high contrast is on, when plain native items are used
//! instead, as the dock's own menu does.

use std::{cell::RefCell, ffi::c_void, ptr};

use muelle_shell::{
    folder::{self, FolderItem},
    icons::IconImage,
    system,
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            AlphaBlend, BACKGROUND_MODE, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, CreateCompatibleDC, CreateDIBSection,
            CreateFontIndirectW, CreateSolidBrush, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS,
            DT_HIDEPREFIX, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
            DrawFocusRect, DrawTextW, FillRect, GetDC, GetSysColor, GetTextExtentPoint32W, HBITMAP,
            HFONT, HGDIOBJ, LOGFONTW, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
            TRANSPARENT,
        },
        UI::{
            Controls::{
                DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_GRAYED,
                ODS_SELECTED,
            },
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, DestroyMenu, GetForegroundWindow, GetMenuItemCount,
                HMENU, InsertMenuItemW, MENUINFO, MENUITEMINFOW, MF_OWNERDRAW, MF_POPUP,
                MFS_DISABLED, MIIM_BITMAP, MIIM_DATA, MIIM_ID, MIIM_STATE, MIIM_STRING,
                MIIM_SUBMENU, MIM_MAXHEIGHT, NONCLIENTMETRICSW, PostMessageW,
                SPI_GETNONCLIENTMETRICS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow,
                SetMenuInfo, SetMenuItemInfoW, SystemParametersInfoW, TPM_RETURNCMD,
                TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_NULL,
            },
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

use crate::{menu::Placement, strings::text};

/// Most recent items listed per folder; the menu is a quick way to the
/// newest things in the folder, not a full folder browser.
const MAX_ITEMS: usize = 20;
/// Longest name shown; longer ones end in "…".
const NAME_CHARS: usize = 64;
/// Row sizes in logical pixels (at 96 dpi), scaled by the display's dpi.
const ICON_LOGICAL: i32 = 32;
const FONT_LOGICAL: i32 = 16;
const ROW_LOGICAL: i32 = 40;
const PAD_X_LOGICAL: i32 = 8;
const GAP_LOGICAL: i32 = 8;
const ARROW_LOGICAL: i32 = 28;
const MIN_WIDTH_LOGICAL: i32 = 200;

/// One owner-drawn row: what to paint, and the icon bitmap to paint it
/// with. Freed when the menu closes.
struct DrawItem {
    label: String,
    bitmap: Option<HBITMAP>,
    icon_width: u32,
    icon_height: u32,
    is_folder: bool,
}

/// The menu being shown.
#[derive(Default)]
struct Open {
    /// Submenus not listed yet, with their folder.
    pending: Vec<(isize, String)>,
    /// What each item opens, by command id minus one.
    commands: Vec<String>,
    /// The items' icons for plain native items, freed when the menu closes.
    bitmaps: Vec<HBITMAP>,
    /// Rows of an owner-drawn menu, by item data minus one.
    draw_items: Vec<DrawItem>,
    /// Tallest each list may be, in pixels (see [`room`]); 0 for no limit.
    max_height: u32,
    /// Whether rows are owner-drawn (large icons and text).
    owner_draw: bool,
    /// The enlarged menu font, deleted when the menu closes.
    font: Option<HFONT>,
    /// Dpi of the display the menu opens on.
    dpi: u32,
    /// Whether the menu follows Windows' dark mode.
    dark: bool,
}

impl Drop for Open {
    fn drop(&mut self) {
        for bitmap in &self.bitmaps {
            // SAFETY: Our own bitmaps; the menu that drew them is destroyed.
            unsafe {
                let _ = DeleteObject((*bitmap).into());
            }
        }
        for item in &self.draw_items {
            if let Some(bitmap) = &item.bitmap {
                // SAFETY: Our own bitmaps; the menu that drew them is destroyed.
                unsafe {
                    let _ = DeleteObject((*bitmap).into());
                }
            }
        }
        if let Some(font) = &self.font {
            // SAFETY: Our own font, no longer selected anywhere.
            unsafe {
                let _ = DeleteObject((*font).into());
            }
        }
    }
}

thread_local! {
    static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
}

/// Shows the contents of `folder` as a menu on the `placement` side of
/// `anchor`, and returns the path of the item chosen (`None` if
/// dismissed). Folders inside are submenus and are never returned.
///
/// Runs a modal loop that keeps dispatching messages to the dock, whose
/// window procedure hands `WM_INITMENUPOPUP` to [`init_popup`] and the
/// owner-draw messages to [`measure_item`] and [`draw_item`]. The caller
/// must not hold the app state meanwhile.
pub fn show(
    owner: HWND,
    folder: &str,
    anchor: POINT,
    dark: bool,
    placement: Placement,
) -> Option<String> {
    crate::menu::apply_theme(dark);
    // SAFETY: The menu is destroyed below, with its submenus.
    let root = unsafe { CreatePopupMenu() }.ok()?;
    let max_height = system::monitor_at(anchor).map_or(0, |monitor| {
        let work = RECT {
            left: monitor.work_left,
            top: monitor.work_top,
            right: monitor.work_right,
            bottom: monitor.work_bottom,
        };
        room(placement, anchor, work)
    });
    let dpi = {
        // SAFETY: `owner` is a live dock window.
        let dpi = unsafe { GetDpiForWindow(owner) };
        if dpi == 0 { 96 } else { dpi }
    };
    // A screen reader or high contrast gets plain native items, which
    // assistive technology knows how to read and recolor.
    let font = if crate::menu::needs_native_menu() {
        None
    } else {
        menu_font(dpi)
    };
    OPEN.with_borrow_mut(|open| {
        *open = Some(Open {
            pending: Vec::new(),
            commands: Vec::new(),
            bitmaps: Vec::new(),
            draw_items: Vec::new(),
            max_height,
            owner_draw: font.is_some(),
            font,
            dpi,
            dark,
        });
    });
    limit_height(root);
    fill(root, folder);

    // SAFETY: Calls on our own menu and window; as for the dock's native
    // menu, the owner must be in front for a click outside to close it.
    let chosen = unsafe {
        let previous = GetForegroundWindow();
        let _ = SetForegroundWindow(owner);
        let chosen = TrackPopupMenuEx(
            root,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | placement.native_flags()).0,
            anchor.x,
            anchor.y,
            owner,
            None,
        );
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(root);
        if chosen.0 == 0 {
            // Dismissing gives the focus back, as the dock's own menu does.
            let _ = SetForegroundWindow(previous);
        }
        chosen.0
    };
    let open = OPEN.with_borrow_mut(Option::take)?;
    usize::try_from(chosen)
        .ok()?
        .checked_sub(1)
        .and_then(|index| open.commands.get(index).cloned())
}

/// Lists a folder's submenu as it opens. `false` for any other menu (the
/// dock's native menu), which is left alone.
pub fn init_popup(menu: HMENU) -> bool {
    let folder = OPEN.with_borrow_mut(|open| {
        let open = open.as_mut()?;
        let index = open
            .pending
            .iter()
            .position(|(pending, _)| *pending == menu.0 as isize)?;
        Some(open.pending.swap_remove(index).1)
    });
    let Some(folder) = folder else {
        return false;
    };
    fill(menu, &folder);
    true
}

/// How tall an owner-drawn row is. `false` for any other menu.
pub fn measure_item(param: LPARAM) -> bool {
    if param.0 == 0 {
        return false;
    }
    // SAFETY: Windows passes its own MEASUREITEMSTRUCT here, valid for the call.
    let measure = unsafe { &mut *(param.0 as *mut MEASUREITEMSTRUCT) };
    let Some((item, dpi, font)) = OPEN.with_borrow(|open| {
        let open = open.as_ref()?;
        let item = open.draw_items.get(measure.itemData.checked_sub(1)?)?;
        Some(((item.label.clone(), item.is_folder), open.dpi, open.font))
    }) else {
        return false;
    };
    let (label, is_folder) = item;
    // This crate's MEASUREITEMSTRUCT carries no DC, so borrow the screen's
    // for the extent query and give it straight back.
    // SAFETY: A screen DC from GetDC(None) is released below.
    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() {
        return false;
    }
    // SAFETY: `hdc` is ours for this call; the font is ours and restored below.
    let previous =
        unsafe { font.map_or_else(HGDIOBJ::default, |font| SelectObject(hdc, font.into())) };
    let wide: Vec<u16> = label.encode_utf16().collect();
    let mut size = SIZE::default();
    // SAFETY: `wide` lives for the call; `size` is a declared-size buffer.
    let _ = unsafe { GetTextExtentPoint32W(hdc, &wide, &mut size) };
    if font.is_some() {
        // SAFETY: `previous` is the object this call selected out.
        unsafe {
            let _ = SelectObject(hdc, previous);
        }
    }
    // SAFETY: Balances the GetDC above.
    unsafe {
        let _ = ReleaseDC(None, hdc);
    }
    let arrow = if is_folder {
        scaled(ARROW_LOGICAL, dpi)
    } else {
        0
    };
    let width = scaled(PAD_X_LOGICAL, dpi)
        + scaled(ICON_LOGICAL, dpi)
        + scaled(GAP_LOGICAL, dpi)
        + size.cx
        + arrow
        + scaled(PAD_X_LOGICAL, dpi);
    measure.itemWidth = width.max(scaled(MIN_WIDTH_LOGICAL, dpi)) as u32;
    measure.itemHeight = scaled(ROW_LOGICAL, dpi) as u32;
    true
}

/// Paints an owner-drawn row. `false` for any other menu.
pub fn draw_item(param: LPARAM) -> bool {
    if param.0 == 0 {
        return false;
    }
    // SAFETY: Windows passes its own DRAWITEMSTRUCT here, valid for the call.
    let draw = unsafe { &*(param.0 as *const DRAWITEMSTRUCT) };
    let Some((label, bitmap, icon_width, icon_height, is_folder, dpi, font, dark)) = OPEN
        .with_borrow(|open| {
            let open = open.as_ref()?;
            let item = open.draw_items.get(draw.itemData.checked_sub(1)?)?;
            Some((
                item.label.clone(),
                item.bitmap,
                item.icon_width,
                item.icon_height,
                item.is_folder,
                open.dpi,
                open.font,
                open.dark,
            ))
        })
    else {
        return false;
    };
    let rc = draw.rcItem;
    let selected = draw.itemState.0 & ODS_SELECTED.0 != 0;
    let disabled = draw.itemState.0 & (ODS_DISABLED.0 | ODS_GRAYED.0) != 0;
    // SAFETY: The draw DC, its rectangles and our bitmaps are all valid
    // for this call; everything selected or created is restored or freed.
    unsafe {
        let background = if selected {
            COLORREF(GetSysColor(COLOR_HIGHLIGHT))
        } else if dark {
            rgb(43, 43, 43)
        } else {
            rgb(249, 249, 249)
        };
        let brush = CreateSolidBrush(background);
        let _ = FillRect(draw.hDC, &rc, brush);
        let _ = DeleteObject(brush.into());

        let foreground = if disabled {
            if dark {
                rgb(128, 128, 128)
            } else {
                rgb(160, 160, 160)
            }
        } else if selected {
            COLORREF(GetSysColor(COLOR_HIGHLIGHTTEXT))
        } else if dark {
            rgb(255, 255, 255)
        } else {
            rgb(27, 27, 27)
        };
        let old_mode = SetBkMode(draw.hDC, TRANSPARENT);
        let old_color = SetTextColor(draw.hDC, foreground);
        let old_font =
            font.map_or_else(HGDIOBJ::default, |font| SelectObject(draw.hDC, font.into()));

        let side = scaled(ICON_LOGICAL, dpi);
        if let Some(bitmap) = bitmap {
            let memory = CreateCompatibleDC(Some(draw.hDC));
            if !memory.is_invalid() {
                let old = SelectObject(memory, bitmap.into());
                let _ = AlphaBlend(
                    draw.hDC,
                    rc.left + scaled(PAD_X_LOGICAL, dpi),
                    rc.top + (rc.bottom - rc.top - side) / 2,
                    side,
                    side,
                    memory,
                    0,
                    0,
                    icon_width as i32,
                    icon_height as i32,
                    BLENDFUNCTION {
                        BlendOp: 0, // AC_SRC_OVER
                        BlendFlags: 0,
                        SourceConstantAlpha: 255,
                        AlphaFormat: 1, // AC_SRC_ALPHA (premultiplied)
                    },
                );
                let _ = SelectObject(memory, old);
                let _ = DeleteDC(memory);
            }
        }

        let right = if is_folder {
            rc.right - scaled(ARROW_LOGICAL, dpi)
        } else {
            rc.right - scaled(PAD_X_LOGICAL, dpi)
        };
        let mut text_rect = RECT {
            left: rc.left + scaled(PAD_X_LOGICAL, dpi) + side + scaled(GAP_LOGICAL, dpi),
            top: rc.top,
            right,
            bottom: rc.bottom,
        };
        let mut wide: Vec<u16> = label.encode_utf16().collect();
        let _ = DrawTextW(
            draw.hDC,
            &mut wide,
            &mut text_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_HIDEPREFIX,
        );
        if is_folder {
            let mut arrow_rect = RECT {
                left: rc.right - scaled(ARROW_LOGICAL, dpi),
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            };
            let mut arrow = [0x203A_u16];
            let _ = DrawTextW(
                draw.hDC,
                &mut arrow,
                &mut arrow_rect,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
        }
        if draw.itemState.0 & ODS_FOCUS.0 != 0 {
            let _ = DrawFocusRect(draw.hDC, &rc);
        }

        if font.is_some() {
            let _ = SelectObject(draw.hDC, old_font);
        }
        let _ = SetTextColor(draw.hDC, old_color);
        let _ = SetBkMode(draw.hDC, BACKGROUND_MODE(old_mode as u32));
    }
    true
}

fn fill(menu: HMENU, folder: &str) {
    // Listing asks the shell for names and icons, which may dispatch
    // messages: the menu state is not borrowed meanwhile. The limit is
    // inside `list`, after its sort: icons are fetched only for the
    // items shown, however many the folder really holds.
    let large_icons = OPEN.with_borrow(|open| open.as_ref().is_some_and(|open| open.owner_draw));
    match folder::list(folder, MAX_ITEMS, large_icons) {
        Err(_) => add_note(menu, text().folder_unavailable),
        Ok(items) if items.is_empty() => add_note(menu, text().folder_empty),
        Ok(items) => {
            for item in items {
                add_item(menu, item);
            }
        }
    }
}

fn add_item(menu: HMENU, item: FolderItem) {
    let owner_draw = OPEN.with_borrow(|open| open.as_ref().is_some_and(|open| open.owner_draw));
    if owner_draw {
        add_item_owner(menu, item);
        return;
    }
    let bitmap = item.icon.as_ref().and_then(bitmap_of);
    let mut info = MENUITEMINFOW {
        cbSize: size_of::<MENUITEMINFOW>() as u32,
        fMask: MIIM_STRING | MIIM_ID,
        ..Default::default()
    };
    // The label lives for the `append` call, which copies it into the menu.
    let label = HSTRING::from(label_of(&item.name));
    if let Some(bitmap) = bitmap {
        info.fMask |= MIIM_BITMAP;
        info.hbmpItem = bitmap;
        OPEN.with_borrow_mut(|open| {
            if let Some(open) = open {
                open.bitmaps.push(bitmap);
            }
        });
    }
    info.dwTypeData = PWSTR(label.as_ptr().cast_mut());
    if item.is_folder {
        // SAFETY: Destroyed with the menu it is attached to below.
        let Ok(submenu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        limit_height(submenu);
        info.fMask |= MIIM_SUBMENU;
        info.hSubMenu = submenu;
        OPEN.with_borrow_mut(|open| {
            if let Some(open) = open {
                open.pending.push((submenu.0 as isize, item.path));
            }
        });
    } else {
        info.wID = OPEN.with_borrow_mut(|open| {
            open.as_mut().map_or(0, |open| {
                open.commands.push(item.path);
                open.commands.len() as u32
            })
        });
    }
    append(menu, &info);
}

/// Adds an owner-drawn row. `InsertMenuItemW` with `MFT_OWNERDRAW` is
/// rejected with `ERROR_INVALID_PARAMETER`, so rows go in with the classic
/// `AppendMenuW(MF_OWNERDRAW)` and their draw index is set afterwards with
/// `SetMenuItemInfoW` — the combination the system measures and draws.
fn add_item_owner(menu: HMENU, item: FolderItem) {
    let bitmap = item.icon.as_ref().and_then(bitmap_of);
    let (icon_width, icon_height) = item
        .icon
        .as_ref()
        .map_or((0, 0), |icon| (icon.width, icon.height));
    let shown = truncated(&item.name);
    let Some(draw_index) = OPEN.with_borrow_mut(|open| {
        let open = open.as_mut()?;
        open.draw_items.push(DrawItem {
            label: shown.clone(),
            bitmap,
            icon_width,
            icon_height,
            is_folder: item.is_folder,
        });
        Some(open.draw_items.len())
    }) else {
        return;
    };
    // The label lives for the `AppendMenuW` call, which copies it.
    let label = HSTRING::from(&shown);
    let (flags, id) = if item.is_folder {
        // SAFETY: Destroyed with the menu it is attached to below.
        let Ok(submenu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        limit_height(submenu);
        OPEN.with_borrow_mut(|open| {
            if let Some(open) = open {
                open.pending.push((submenu.0 as isize, item.path.clone()));
            }
        });
        (MF_OWNERDRAW | MF_POPUP, submenu.0 as usize)
    } else {
        let id = OPEN.with_borrow_mut(|open| {
            open.as_mut().map_or(0, |open| {
                open.commands.push(item.path.clone());
                open.commands.len() as u32
            })
        });
        (MF_OWNERDRAW, id as usize)
    };
    // SAFETY: `label` lives for the call, which copies it into the menu.
    let appended = unsafe { AppendMenuW(menu, flags, id, PCWSTR(label.as_ptr())) };
    if appended.is_err() {
        muelle_shell::log::line(&format!("folder_menu: no se pudo añadir «{shown}»"));
        return;
    }
    // SAFETY: Our own menu.
    let position = unsafe { GetMenuItemCount(Some(menu)) }.max(1) as u32 - 1;
    let info = MENUITEMINFOW {
        cbSize: size_of::<MENUITEMINFOW>() as u32,
        fMask: MIIM_DATA,
        dwItemData: draw_index,
        ..Default::default()
    };
    // SAFETY: `position` is the row just appended; `info` lives for the call.
    let _ = unsafe { SetMenuItemInfoW(menu, position, true, &info) };
}

/// How tall a list may be: the space between the anchor and the far edge of
/// the work area, which already leaves out the menu bar and the dock.
///
/// Windows lets a long menu grow to the whole screen and gives it scroll
/// arrows at both ends, but the dock and the menu bar stay above it: they
/// covered those arrows and the last items could not be reached (issue #56).
/// Kept within this room, the arrows show and scroll the list on hover, as
/// in any Windows menu.
fn room(placement: Placement, anchor: POINT, work: RECT) -> u32 {
    let height = match placement {
        Placement::Above => anchor.y - work.top,
        Placement::Below => work.bottom - anchor.y,
        Placement::Left | Placement::Right => work.bottom - work.top,
    };
    u32::try_from(height).unwrap_or(0)
}

/// Applies [`room`] to `menu`, the root list or a folder's submenu.
fn limit_height(menu: HMENU) {
    let max_height = OPEN.with_borrow(|open| open.as_ref().map_or(0, |open| open.max_height));
    if max_height == 0 {
        return;
    }
    let info = MENUINFO {
        cbSize: size_of::<MENUINFO>() as u32,
        fMask: MIM_MAXHEIGHT,
        cyMax: max_height,
        ..Default::default()
    };
    // SAFETY: Our own menu; `info` lives for the call.
    unsafe {
        let _ = SetMenuInfo(menu, &info);
    }
}

/// A line that cannot be chosen: the folder is empty or unavailable.
fn add_note(menu: HMENU, note: &str) {
    let label = HSTRING::from(note);
    append(
        menu,
        &MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_STRING | MIIM_STATE,
            fState: MFS_DISABLED,
            dwTypeData: PWSTR(label.as_ptr().cast_mut()),
            ..Default::default()
        },
    );
}

fn append(menu: HMENU, info: &MENUITEMINFOW) {
    // SAFETY: `info` and the strings it points to live for the call, which
    // copies them into the menu.
    unsafe {
        let end = GetMenuItemCount(Some(menu)).max(0) as u32;
        let _ = InsertMenuItemW(menu, end, true, info);
    }
}

/// The name truncated for a menu row: longer ones end in "…".
fn truncated(name: &str) -> String {
    if name.chars().count() > NAME_CHARS {
        let mut short: String = name.chars().take(NAME_CHARS - 1).collect();
        short.push('…');
        short
    } else {
        name.to_owned()
    }
}

/// The name as a plain menu shows it: `&` is the access key marker, so it
/// is doubled. Owner-drawn rows keep the single `&` and let `DrawTextW`
/// hide it in favor of the underlined letter.
fn label_of(name: &str) -> String {
    truncated(name).replace('&', "&&")
}

/// A menu draws a 32-bit top-down bitmap with premultiplied alpha blended,
/// which is what the icon already is.
fn bitmap_of(icon: &IconImage) -> Option<HBITMAP> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: icon.width as i32,
            // A negative height specifies top-down rows.
            biHeight: -(icon.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = ptr::null_mut();
    // SAFETY: The section is created for exactly these dimensions; the copy
    // writes `width * height * 4` bytes, the size of both buffers.
    unsafe {
        let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let size = icon.width as usize * icon.height as usize * 4;
        if bits.is_null() || icon.bgra.len() != size {
            let _ = DeleteObject(bitmap.into());
            return None;
        }
        ptr::copy_nonoverlapping(icon.bgra.as_ptr(), bits.cast::<u8>(), size);
        Some(bitmap)
    }
}

/// Logical pixels at 96 dpi, scaled to `dpi`.
fn scaled(logical: i32, dpi: u32) -> i32 {
    (logical * dpi as i32 + 48) / 96
}

/// The system menu font at the folder menu's size: same face the user
/// picked for menus, taller.
fn menu_font(dpi: u32) -> Option<HFONT> {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: `metrics` is a buffer of the declared size, owned by this call.
    unsafe {
        SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            Some((&raw mut metrics).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .ok()?;
    }
    let mut font: LOGFONTW = metrics.lfMenuFont;
    font.lfHeight = -scaled(FONT_LOGICAL, dpi).max(1);
    // SAFETY: `font` lives for the call; a null handle means failure.
    let created = unsafe { CreateFontIndirectW(&font) };
    (!created.is_invalid()).then_some(created)
}

const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_fit_between_the_menu_bar_and_the_dock() {
        let work = RECT {
            left: 0,
            top: 35,
            right: 1920,
            bottom: 987,
        };
        let anchor = |x, y| POINT { x, y };
        // Above an icon of a bottom dock: up to the menu bar.
        assert_eq!(room(Placement::Above, anchor(960, 980), work), 945);
        // Below an icon of a top dock: down to the work area's bottom.
        assert_eq!(room(Placement::Below, anchor(960, 100), work), 887);
        // Beside an icon of a side dock: the whole height between them.
        assert_eq!(room(Placement::Right, anchor(90, 500), work), 952);
        assert_eq!(room(Placement::Left, anchor(1830, 500), work), 952);
        // An anchor outside the work area leaves no room: no limit is set.
        assert_eq!(room(Placement::Above, anchor(960, 20), work), 0);
    }

    #[test]
    fn label_of_should_double_ampersands() {
        assert_eq!(label_of("Tom & Jerry"), "Tom && Jerry");
    }

    #[test]
    fn label_of_should_shorten_very_long_names() {
        let label = label_of(&"x".repeat(NAME_CHARS + 10));
        assert_eq!(label.chars().count(), NAME_CHARS);
        assert!(label.ends_with('…'));
    }

    #[test]
    fn sizes_scale_with_dpi() {
        assert_eq!(scaled(ICON_LOGICAL, 96), 32);
        assert_eq!(scaled(ICON_LOGICAL, 144), 48);
        assert_eq!(scaled(ROW_LOGICAL, 120), 50);
    }
}
