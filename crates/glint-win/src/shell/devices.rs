//! Portable devices in This PC. Their shell IDs are not paths and can contain a device serial.

use super::{IdList, PictureKind, ShellItem, display_name, items_in};
use crate::com::Sta;
use crate::error::{CallError, Named};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{fmt, slice};
use windows::Win32::Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{IBindCtx, IStream};
use windows::Win32::System::SystemServices::{SFGAO_FOLDER, SFGAO_STREAM};
use windows::Win32::UI::Shell::{
    BHID_Stream, FOLDERID_ComputerFolder, ILClone, ILGetSize, IShellItem, IShellItem2, KF_FLAG_DEFAULT,
    SHGetIDListFromObject, SHGetKnownFolderItem, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY,
};
use windows::core::{GUID, Interface as _};

/// A camera, phone or other Windows Portable Device listed by the shell.
#[derive(Clone, PartialEq, Eq)]
pub struct PortableDevice {
    name: String,
    parsing_name: OsString,
}

fn identifier(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl fmt::Debug for PortableDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortableDevice")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl PortableDevice {
    /// Stable address component, without exposing the shell's device serial in saved paths.
    #[must_use]
    pub fn id(&self) -> u64 {
        identifier(self.parsing_name.as_encoded_bytes())
    }

    /// Resolves a virtual drive using the devices that are connected now.
    ///
    /// # Errors
    /// When enumeration fails or the device is no longer connected.
    pub fn find(id: u64) -> io::Result<Self> {
        let _com = apartment()?;
        connected()
            .map_err(failure)?
            .into_iter()
            .find(|device| device.id() == id)
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    /// The device's friendly name, as shown by File Explorer.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Lists the device's storage roots. Call on a worker thread.
    ///
    /// # Errors
    ///
    /// When the device has gone or the shell can't enumerate it.
    pub fn items(&self) -> io::Result<Vec<PortableItem>> {
        let _com = apartment()?;
        if self.parsing_name.is_empty() {
            return Ok(Vec::new());
        }
        let item = ShellItem::from_path(Path::new(&self.parsing_name)).map_err(failure)?;
        children(item.get())
    }

    /// A disconnected device for window tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fake(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            parsing_name: OsString::new(),
        }
    }
}

/// An entry on a camera or phone. Only the opaque shell ID crosses threads, never a COM interface.
#[derive(Clone, PartialEq, Eq)]
pub struct PortableItem {
    id: Arc<[u8]>,
    name: String,
    folder: bool,
    size: Option<u64>,
    modified: i64,
}

impl fmt::Debug for PortableItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortableItem")
            .field("folder", &self.folder)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

fn failure(error: CallError) -> io::Error {
    windows::core::Error::from(error).into()
}

/// # Errors
/// When COM can't be initialized on this thread.
fn apartment() -> io::Result<Option<Sta>> {
    match Sta::enter() {
        Ok(sta) => Ok(Some(sta)),
        Err(error) if error.code() == RPC_E_CHANGED_MODE => Ok(None),
        Err(error) => Err(failure(error)),
    }
}

/// # Errors
/// When the shell can't enumerate the device or identify an entry.
fn children(folder: &IShellItem) -> io::Result<Vec<PortableItem>> {
    items_in(folder)
        .map_err(failure)?
        .iter()
        .map(PortableItem::from_item)
        .collect()
}

impl PortableItem {
    /// Distinguishes sibling items whose display names are identical.
    #[must_use]
    pub fn id(&self) -> u64 {
        identifier(&self.id)
    }

    /// Last write time in milliseconds since the Unix epoch, or zero if unavailable.
    #[must_use]
    pub fn modified(&self) -> i64 {
        self.modified
    }

    /// # Errors
    /// When Windows can't identify, classify or name this item.
    fn from_item(item: &IShellItem) -> io::Result<Self> {
        const SIZE: PROPERTYKEY = PROPERTYKEY {
            fmtid: GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac),
            pid: 12,
        };
        const MODIFIED: PROPERTYKEY = PROPERTYKEY {
            fmtid: SIZE.fmtid,
            pid: 14,
        };
        const NAME: PROPERTYKEY = PROPERTYKEY {
            fmtid: GUID::from_u128(0x41cf5ae0_f75a_4806_bd87_59c7d9248eb9),
            pid: 100,
        };
        // SAFETY: Windows allocates a complete absolute ID list for a live shell item. The list owns it until copied.
        let ids = unsafe { IdList::from_raw(SHGetIDListFromObject(item)?) }.ok_or(io::ErrorKind::InvalidData)?;
        // SAFETY: the list is valid for the size Windows returns, including the terminator.
        let id = unsafe { slice::from_raw_parts(ids.as_ptr().cast::<u8>(), ILGetSize(Some(ids.as_ptr())) as usize) };
        let flags = SFGAO_FOLDER | SFGAO_STREAM;
        // SAFETY: a live item and flags by value.
        let folder = unsafe { item.GetAttributes(flags)? } & flags == SFGAO_FOLDER;
        let props = item.cast::<IShellItem2>().ok().filter(|_| !folder);
        // SAFETY: both keys live through each call. GetString hands over a COM-allocated string.
        let (name, size, modified) = unsafe {
            let name = props
                .as_ref()
                .and_then(|p| p.GetString(&NAME).ok())
                .map(|p| crate::com::CoTaskString::new(p).to_os_string());
            let size = props.as_ref().and_then(|p| p.GetUInt64(&SIZE).ok());
            let modified = props
                .as_ref()
                .and_then(|p| p.GetFileTime(&MODIFIED).ok())
                .map(|time| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime))
                .filter(|ticks| *ticks != 0)
                .and_then(crate::time::unix_ms)
                .unwrap_or_default();
            (name, size, modified)
        };
        let name = name
            .filter(|n| !n.is_empty())
            .or_else(|| display_name(item, SIGDN_NORMALDISPLAY))
            .and_then(|n| n.into_string().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(Self {
            id: Arc::from(id),
            name,
            folder,
            size,
            modified,
        })
    }

    /// # Errors
    /// When the object is no longer available.
    fn shell_item(&self) -> io::Result<ShellItem> {
        if self.id.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        // SAFETY: the bytes are a complete PIDL copied in from_item. ILClone hands over an owned copy.
        let ids = unsafe { IdList::from_raw(ILClone(self.id.as_ptr().cast())) }.ok_or(io::ErrorKind::OutOfMemory)?;
        ShellItem::from_id_list(&ids).map_err(failure)
    }

    /// The entry's display name, not a local path.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name only if it is safe as a single Windows file name.
    #[must_use]
    pub fn filename(&self) -> Option<&str> {
        safe_name(&self.name).then_some(&self.name)
    }

    /// Whether the entry can contain children.
    #[must_use]
    pub fn is_folder(&self) -> bool {
        self.folder
    }

    /// File size in bytes, when known.
    #[must_use]
    pub fn size(&self) -> Option<u64> {
        self.size
    }

    /// Lists one level of the folder on a worker thread.
    ///
    /// # Errors
    /// When the item isn't a folder or the device can't list its contents.
    pub fn items(&self) -> io::Result<Vec<Self>> {
        if !self.folder {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let _com = apartment()?;
        children(self.shell_item()?.get())
    }

    /// Reads a shell thumbnail in BGRA order, including for formats the app itself can't decode.
    ///
    /// # Errors
    /// When no thumbnail is available, or its edge would exceed 2048 pixels.
    pub fn thumbnail(&self, edge: u16) -> io::Result<crate::gdi::Pixels> {
        if self.folder || !(1..=2048).contains(&edge) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let _com = apartment()?;
        let bitmap = self
            .shell_item()?
            .picture(edge, PictureKind::THUMBNAIL_ONLY)
            .map_err(failure)?;
        let mut pixels = bitmap.pixels(u32::from(edge)).ok_or(io::ErrorKind::InvalidData)?;
        if pixels.bgra.iter().skip(3).step_by(4).all(|&alpha| alpha == 0) {
            for alpha in pixels.bgra.iter_mut().skip(3).step_by(4) {
                *alpha = 255;
            }
        }
        Ok(pixels)
    }

    /// Reads at most `max` bytes on a worker thread, returning only a complete file.
    ///
    /// # Errors
    /// When the file exceeds the limit or can't be read.
    pub fn preview_bytes(&self, max: usize) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.transfer(&mut bytes, max as u64, &AtomicBool::new(false))?;
        Ok(bytes)
    }

    /// Copies a file to a new local path, publishing it only on success. Call on a worker thread.
    ///
    /// # Errors
    /// When the device can't provide the file, the destination is occupied or the local write fails.
    pub fn copy_to(&self, target: &Path) -> io::Result<u64> {
        self.copy_until(target, &AtomicBool::new(false))
    }

    /// As [`Self::copy_to`], checking `stop` between device reads and before publishing the file.
    ///
    /// # Errors
    /// As [`Self::copy_to`], or [`io::ErrorKind::Interrupted`] when cancelled.
    pub fn copy_until(&self, target: &Path, stop: &AtomicBool) -> io::Result<u64> {
        copy_new(target, stop, |file| self.transfer(file, u64::MAX, stop))
    }

    /// # Errors
    /// When the device can't give a stream, its length is wrong, or writing fails.
    fn transfer(&self, output: &mut impl Write, limit: u64, stop: &AtomicBool) -> io::Result<u64> {
        if self.folder {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        if self.size.is_some_and(|size| size > limit) {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let _com = apartment()?;
        let item = self.shell_item()?;
        // SAFETY: a live shell item, no bind context and the handler's ID by reference.
        let stream: IStream = unsafe { item.get().BindToHandler(None::<&IBindCtx>, &BHID_Stream) }?;
        let mut buf = vec![0_u8; 128 * 1024];
        let mut total = 0_u64;
        loop {
            check_stop(stop)?;
            let mut read = 0;
            let request = limit.saturating_sub(total).saturating_add(1).min(buf.len() as u64);
            let count = u32::try_from(request).map_err(|_| io::ErrorKind::InvalidInput)?;
            // SAFETY: at most buf.len() bytes and an initialized count for the stream to fill.
            let result = unsafe { stream.Read(buf.as_mut_ptr().cast(), count, Some(&raw mut read)) };
            check_stop(stop)?;
            result.ok()?;
            if read == 0 {
                break;
            }
            total = total.checked_add(u64::from(read)).ok_or(io::ErrorKind::FileTooLarge)?;
            if total > limit {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            output.write_all(buf.get(..read as usize).ok_or(io::ErrorKind::InvalidData)?)?;
        }
        if self.size.is_some_and(|size| size != total) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(total)
    }

    /// A detached file or folder for window tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fake(name: &str, folder: bool) -> Self {
        Self {
            name: name.to_owned(),
            folder,
            size: None,
            modified: 0,
            id: Arc::default(),
        }
    }
}

fn safe_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.encode_utf16().count() > 255
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        && !stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}

/// # Errors
/// Returns `Interrupted` once the caller has asked to stop.
fn check_stop(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

/// # Errors
/// When cancelled, the write fails or a file already exists at the destination.
fn copy_new(target: &Path, stop: &AtomicBool, write: impl FnOnce(&mut File) -> io::Result<u64>) -> io::Result<u64> {
    static ATTEMPT: AtomicU64 = AtomicU64::new(0);
    check_stop(stop)?;
    if !target.file_name().and_then(|s| s.to_str()).is_some_and(safe_name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if target.try_exists()? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let tmp = target.with_file_name(format!(
        ".glint-device-{}-{}.tmp",
        std::process::id(),
        ATTEMPT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = File::options().write(true).create_new(true).share_mode(0).open(&tmp)?;
    let bytes = write(&mut file).and_then(|size| {
        check_stop(stop)?;
        file.sync_all()?;
        Ok(size)
    });
    drop(file);
    let result = bytes.and_then(|size| {
        check_stop(stop)?;
        crate::files::move_no_replace(&tmp, target)?;
        Ok(size)
    });
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn is_portable(name: &str) -> bool {
    const WPD: &str = "#{6ac27878-a6fa-4155-ba85-f98f491d4f33}";
    name.get(name.len().saturating_sub(WPD.len())..)
        .is_some_and(|end| end.eq_ignore_ascii_case(WPD))
}

/// Lists WPD devices without opening their storage or reading any files.
///
/// # Errors
///
/// When the shell cannot enumerate This PC. Requires a COM apartment.
pub fn connected() -> Result<Vec<PortableDevice>, CallError> {
    // SAFETY: the folder ID lives through the call and no access token is passed.
    let pc: IShellItem = unsafe { SHGetKnownFolderItem(&FOLDERID_ComputerFolder, KF_FLAG_DEFAULT, None) }
        .named("SHGetKnownFolderItem")?;
    let items = items_in(&pc)?;
    Ok(items
        .iter()
        .filter_map(|item| {
            let parsing_name = display_name(item, SIGDN_DESKTOPABSOLUTEPARSING)?;
            if !is_portable(parsing_name.to_str()?) {
                return None;
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "only the displayed label is text; opening uses the original shell ID"
            )]
            let name = display_name(item, SIGDN_NORMALDISPLAY)?.to_string_lossy().into_owned();
            Some(PortableDevice { name, parsing_name })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_names_always_stay_in_the_chosen_folder() {
        for invalid in [
            "", ".", "..", ".\\file", "../../x", "x:y", "x.", "x ", "NUL.jpg", "CoM2", "a\0b", "Lpt².x", "PRN .zip",
        ] {
            assert_eq!(PortableItem::fake(invalid, false).filename(), None);
        }
        assert_eq!(PortableItem::fake("Фото 1.JPG", false).filename(), Some("Фото 1.JPG"));
    }

    #[test]
    fn a_failed_copy_leaves_no_file_and_an_existing_target_wins() {
        let folder = std::env::temp_dir().join(format!("glint-device-test-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("picture.jpg");
        let stop = AtomicBool::new(false);
        let result = copy_new(&path, &stop, |file| {
            file.write_all(b"partial")?;
            Err(io::ErrorKind::UnexpectedEof.into())
        });
        assert!(result.is_err());
        assert_eq!(folder.read_dir().unwrap().count(), 0);
        let result = copy_new(&path, &stop, |file| {
            file.write_all(b"read")?;
            fs::write(&path, b"existing")?;
            Ok(4)
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        fs::remove_file(path).unwrap();
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn a_cancelled_import_discards_the_partial_file_and_never_publishes_it() {
        let folder = std::env::temp_dir().join(format!("glint-device-stop-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("movie.mov");
        let stop = AtomicBool::new(false);
        let result = copy_new(&path, &stop, |file| {
            file.write_all(b"first block")?;
            stop.store(true, Ordering::Relaxed);
            Ok(11)
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        let result = PortableItem::fake("movie.mov", false).copy_until(&path, &stop);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(folder.read_dir().unwrap().count(), 0);
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    #[ignore = "requires a connected camera and reads one photo without modifying the device"]
    fn a_connected_camera_lists_and_transfers_a_photo() {
        let device = Sta::run(connected)
            .unwrap()
            .into_iter()
            .find(|d| d.name().contains("Canon"))
            .expect("connected camera");
        let mut stack = vec![device.items().expect("storages")];
        let mut chosen = None;
        while let Some(items) = stack.pop() {
            eprintln!(
                "Listed {} items, {} folders, {} sized",
                items.len(),
                items.iter().filter(|i| i.folder).count(),
                items.iter().filter(|i| i.size.is_some()).count()
            );
            for ext in ["jpg", "cr2", "mov"] {
                if let Some(item) = items
                    .iter()
                    .find(|item| !item.folder && item.name.to_ascii_lowercase().ends_with(ext))
                {
                    eprintln!(
                        "Thumbnail {ext}: {:?}",
                        item.thumbnail(512).map(|v| (v.width, v.height))
                    );
                }
            }
            if let Some(photo) = items
                .iter()
                .find(|i| !i.folder && i.name.to_ascii_lowercase().ends_with(".jpg"))
            {
                chosen = Some(photo.clone());
                break;
            }
            for item in items.into_iter().filter(|i| i.folder) {
                stack.push(item.items().expect("listed a folder"));
            }
        }
        let file = chosen.expect("photo found");
        let bytes = file.preview_bytes(40 << 20).expect("preview");
        assert!(bytes.starts_with(&[0xff, 0xd8]));
        let path = std::env::temp_dir().join(format!("glint-device-test-{}.bin", std::process::id()));
        let written = file.copy_to(&path).expect("copy");
        let same = fs::read(&path).is_ok_and(|saved| saved == bytes);
        fs::remove_file(path).unwrap();
        assert!(same && written == bytes.len() as u64);
    }

    #[test]
    fn devices_are_not_drives_or_other_shell_places() {
        assert!(is_portable(
            r"::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\\\?\usb#vendor#device#{6AC27878-A6FA-4155-BA85-F98F491D4F33}"
        ));
        for name in [
            r"C:\",
            "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}",
            r"\\server\share",
            "",
        ] {
            assert!(!is_portable(name));
        }
    }

    #[test]
    fn connected_devices_have_shell_ids() {
        let _sta = Sta::enter().expect("the test runs in an apartment");
        for device in connected().expect("Windows lists This PC") {
            assert!(!device.name().is_empty());
            assert!(IdList::parse(Path::new(&device.parsing_name)).is_ok());
            assert!(!format!("{device:?}").contains("6ac27878"));
        }
    }
}
