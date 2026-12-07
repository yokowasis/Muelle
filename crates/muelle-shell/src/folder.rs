//! A folder's contents as Explorer lists them, for the dock's folder menu,
//! and the standard dialog to choose that folder.

use std::{
    cmp::Ordering,
    fs, io,
    os::windows::fs::MetadataExt,
    time::{SystemTime, UNIX_EPOCH},
};

use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND},
        Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        UI::{
            Shell::{
                Common::COMDLG_FILTERSPEC, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
                FOS_NODEREFERENCELINKS, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
                IShellItem, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_DISPLAYNAME,
                SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SMALLICON, SHGetFileInfoW, SIGDN_FILESYSPATH,
                StrCmpLogicalW,
            },
            WindowsAndMessaging::DestroyIcon,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

use crate::icons::{IconImage, icon_image};

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;

/// An item of a folder, as Explorer shows it.
#[derive(Clone, Debug)]
pub struct FolderItem {
    pub path: String,
    /// The name Explorer shows: without `.lnk`, and without the extension
    /// when Explorer hides extensions.
    pub name: String,
    pub is_folder: bool,
    /// When the item itself was last modified (a shortcut's own date, not
    /// its target's); the epoch when that cannot be read.
    pub modified: SystemTime,
    /// Explorer's icon, `None` if the shell has none.
    pub icon: Option<IconImage>,
}

/// The most recent `limit` items of `folder`, oldest first: the newest
/// item comes last, right beside the dock icon that opened the menu.
/// Folders and files are mixed by date. Hidden and system items are left
/// out, as in Explorer by default (`desktop.ini`). With `large_icons`,
/// each icon is the shell's large icon instead of its small one.
///
/// Selecting the most recent has to see every entry, so enumerating
/// `folder` costs O(n) in its size either way; what the limit saves is the
/// shell work per item. The first pass asks the shell for nothing — a
/// directory entry's metadata is enough to filter, date and order every
/// item — and only the `limit` items finally shown get their exact
/// Explorer display name and icon. A folder with far more items than
/// `limit` therefore costs little more than one with exactly `limit`.
///
/// Requires COM to be initialized on the calling thread.
pub fn list(folder: &str, limit: usize, large_icons: bool) -> io::Result<Vec<FolderItem>> {
    let items: Vec<FolderItem> = fs::read_dir(folder)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 {
                return None;
            }
            let path = entry.path();
            // Through links too: a junction to a folder opens like one.
            let is_folder = fs::metadata(&path).is_ok_and(|meta| meta.is_dir());
            Some(FolderItem {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: path.to_string_lossy().into_owned(),
                is_folder,
                modified: meta.modified().unwrap_or(UNIX_EPOCH),
                icon: None,
            })
        })
        .collect();
    let mut items = select_recent(items, limit);
    for item in &mut items {
        if let Some(name) = display_name(&item.path) {
            item.name = name;
        }
        item.icon = shell_icon(&item.path, large_icons);
    }
    Ok(items)
}

/// Keeps the `limit` most recently modified items and returns them oldest
/// first, so the newest is the last item. Equal dates keep Explorer's
/// logical name order (and so end up reversed with the rest).
fn select_recent(mut items: Vec<FolderItem>, limit: usize) -> Vec<FolderItem> {
    items.sort_by(recent_order);
    items.truncate(limit);
    items.reverse();
    items
}

fn recent_order(a: &FolderItem, b: &FolderItem) -> Ordering {
    b.modified.cmp(&a.modified).then_with(|| {
        // SAFETY: Both strings live for the call.
        unsafe { StrCmpLogicalW(&HSTRING::from(&a.name), &HSTRING::from(&b.name)) }.cmp(&0)
    })
}

/// The display name the shell gives `path`: without `.lnk`, and without
/// the extension when Explorer hides extensions.
fn display_name(path: &str) -> Option<String> {
    let mut info = SHFILEINFOW::default();
    // SAFETY: `info` is a buffer of the declared size, owned by this call.
    let found = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(path),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&raw mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_DISPLAYNAME,
        )
    };
    if found == 0 {
        return None;
    }
    let length = info
        .szDisplayName
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(info.szDisplayName.len());
    let name = String::from_utf16_lossy(&info.szDisplayName[..length]);
    (!name.is_empty()).then_some(name)
}

/// The shell's icon for `path` — its large icon, or its small one when
/// `large` is false — or `None` if the shell has none. Asked through
/// `SHGetFileInfo`, a shortcut shows its target's icon with the shortcut
/// overlay, as in Explorer.
fn shell_icon(path: &str, large: bool) -> Option<IconImage> {
    let mut info = SHFILEINFOW::default();
    let flags = SHGFI_ICON
        | if large {
            SHGFI_LARGEICON
        } else {
            SHGFI_SMALLICON
        };
    // SAFETY: `info` is a buffer of the declared size; the icon written to it
    // is ours and destroyed below.
    let found = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(path),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&raw mut info),
            size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if found == 0 || info.hIcon.is_invalid() {
        return None;
    }
    let image = icon_image(info.hIcon);
    // SAFETY: SHGetFileInfo gave us this icon; it is not used afterward.
    unsafe {
        let _ = DestroyIcon(info.hIcon);
    }
    image
}

/// Asks for a folder with the standard Windows dialog, opened at `initial`;
/// `None` if the user cancels. `owner` is the window the dialog belongs to.
///
/// Initializes COM on the calling thread for the duration of the call.
#[must_use]
pub fn pick(owner: isize, initial: Option<&str>) -> Option<String> {
    pick_with(owner, initial, Pick::Folder)
}

/// Asks for an app, a shortcut or any other file with the standard Windows
/// dialog, opened next to `initial`; `None` if the user cancels. A shortcut
/// is returned as itself, not its target, so its arguments are kept (as for
/// pins, issue #8). `apps` and `all` name the dialog's two file types: apps
/// and shortcuts, and every file.
///
/// Initializes COM on the calling thread for the duration of the call.
#[must_use]
pub fn pick_file(owner: isize, initial: Option<&str>, apps: &str, all: &str) -> Option<String> {
    pick_with(owner, initial, Pick::File { apps, all })
}

/// What the standard dialog asks for.
#[derive(Clone, Copy)]
enum Pick<'a> {
    Folder,
    /// Names of the two file types listed.
    File {
        apps: &'a str,
        all: &'a str,
    },
}

fn pick_with(owner: isize, initial: Option<&str>, kind: Pick<'_>) -> Option<String> {
    // SAFETY: Balanced below, once every COM object is released.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let picked = pick_in_apartment(owner, initial, kind);
    if com.is_ok() {
        // SAFETY: Balances the successful initialization above.
        unsafe { CoUninitialize() };
    }
    picked.ok()
}

/// The folder a dialog opens in: `initial` itself for a folder, the folder
/// holding it for a file. `None` for anything that is not a path (a URI).
fn start_folder(initial: &str, kind: Pick<'_>) -> Option<String> {
    match kind {
        Pick::Folder => Some(initial.to_owned()),
        Pick::File { .. } => std::path::Path::new(initial)
            .parent()
            .filter(|parent| parent.is_absolute())
            .map(|parent| parent.to_string_lossy().into_owned()),
    }
}

fn pick_in_apartment(
    owner: isize,
    initial: Option<&str>,
    kind: Pick<'_>,
) -> windows::core::Result<String> {
    // SAFETY: COM calls with arguments that live for each call; the path the
    // dialog returns is freed once copied.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let options = dialog.GetOptions()? | FOS_FORCEFILESYSTEM;
        match kind {
            Pick::Folder => dialog.SetOptions(options | FOS_PICKFOLDERS)?,
            Pick::File { apps, all } => {
                dialog.SetOptions(options | FOS_FILEMUSTEXIST | FOS_NODEREFERENCELINKS)?;
                let (apps, all) = (HSTRING::from(apps), HSTRING::from(all));
                let types = [
                    COMDLG_FILTERSPEC {
                        pszName: PCWSTR(apps.as_ptr()),
                        pszSpec: w!("*.exe;*.lnk;*.url;*.appref-ms"),
                    },
                    COMDLG_FILTERSPEC {
                        pszName: PCWSTR(all.as_ptr()),
                        pszSpec: w!("*.*"),
                    },
                ];
                dialog.SetFileTypes(&types)?;
            }
        }
        if let Some(start) = initial
            .and_then(|path| start_folder(path, kind))
            .and_then(|path| {
                SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(path), None).ok()
            })
        {
            let _ = dialog.SetFolder(&start);
        }
        // Cancelling is an error here, and ends the pick.
        dialog.Show(Some(HWND(owner as *mut _)))?;
        let raw = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        path.map_err(|_| E_FAIL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, is_folder: bool, days: u64) -> FolderItem {
        FolderItem {
            path: name.into(),
            name: name.into(),
            is_folder,
            modified: UNIX_EPOCH + std::time::Duration::from_secs(days * 86_400),
            icon: None,
        }
    }

    #[test]
    fn a_file_dialog_opens_where_the_current_file_is_and_ignores_uris() {
        let file = Pick::File { apps: "", all: "" };
        assert_eq!(
            start_folder(r"C:\Apps\Calendar.lnk", file).as_deref(),
            Some(r"C:\Apps")
        );
        assert_eq!(start_folder("outlookcal:", file), None);
        assert_eq!(start_folder("ms-clock:", file), None);
        assert_eq!(
            start_folder(r"D:\Racc", Pick::Folder).as_deref(),
            Some(r"D:\Racc")
        );
    }

    #[test]
    fn select_recent_should_keep_the_newest_and_put_the_newest_last() {
        // Folders and files mixed by date; day 1 is the oldest.
        let items = vec![
            item("file10", false, 5),
            item("Zeta", true, 9),
            item("file2", false, 9),
            item("alpha", true, 1),
            item("Beta", false, 7),
        ];
        let kept = select_recent(items, 3);
        let names: Vec<&str> = kept.iter().map(|item| item.name.as_str()).collect();
        // The three newest are Beta (7) and the two of day 9; shown
        // oldest first, newest last.
        assert_eq!(names, ["Beta", "Zeta", "file2"]);
    }

    #[test]
    fn select_recent_should_sort_equal_dates_by_logical_name() {
        let mut items = [item("file10", false, 4), item("file2", false, 4)];
        items.sort_by(recent_order);
        let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["file2", "file10"]);
    }

    #[test]
    fn list_should_leave_out_hidden_items_and_mark_folders() -> io::Result<()> {
        // SAFETY: The shell needs COM on this test thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let root = std::env::temp_dir().join(format!("muelle-folder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Sub"))?;
        fs::write(root.join("note.txt"), b"x")?;
        fs::write(root.join("hidden.txt"), b"x")?;
        let hidden = HSTRING::from(root.join("hidden.txt").to_string_lossy().as_ref());
        // SAFETY: The path lives for the call.
        unsafe {
            windows::Win32::Storage::FileSystem::SetFileAttributesW(
                &hidden,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_HIDDEN),
            )?;
        }
        let items = list(&root.to_string_lossy(), usize::MAX, false)?;
        let _ = fs::remove_dir_all(&root);
        // Order is by date here, so compare as a set.
        let mut found: Vec<(bool, bool)> = items
            .iter()
            .map(|item| (item.is_folder, item.path.ends_with("note.txt")))
            .collect();
        found.sort();
        assert_eq!(found, [(false, true), (true, false)]);
        Ok(())
    }
}
