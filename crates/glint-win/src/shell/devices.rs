//! Portable devices in This PC. Their shell IDs are not paths and can contain a device serial.

use super::{IdList, display_name, items_in};
use crate::error::{CallError, Named};
use glint_num::size_u32;
use std::ffi::OsString;
use std::fmt;
use std::path::Path;
use windows::Win32::UI::Shell::{
    FOLDERID_ComputerFolder, IShellItem, KF_FLAG_DEFAULT, SEE_MASK_FLAG_NO_UI, SEE_MASK_IDLIST, SEE_MASK_NOASYNC,
    SHELLEXECUTEINFOW, SHGetKnownFolderItem, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::w;

/// A camera, phone or other Windows Portable Device listed by the shell.
#[derive(Clone, PartialEq, Eq)]
pub struct PortableDevice {
    name: String,
    parsing_name: OsString,
}

impl fmt::Debug for PortableDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortableDevice")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl PortableDevice {
    /// The device's friendly name, as shown by File Explorer.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Browses the device in its Windows shell folder, with the explicit Windows open verb.
    ///
    /// # Errors
    ///
    /// When the device has gone or the shell can't open it. Requires a COM apartment.
    pub fn open(&self) -> Result<(), CallError> {
        let pidl = IdList::parse(Path::new(&self.parsing_name))?;
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_u32::<SHELLEXECUTEINFOW>(),
            fMask: SEE_MASK_IDLIST | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: w!("open"),
            lpIDList: pidl.as_ptr().cast_mut().cast(),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // SAFETY: the parsed ID list lives through this synchronous call and the verb is a literal.
        unsafe { ShellExecuteExW(&raw mut info) }.named("ShellExecuteExW")
    }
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
        let _sta = crate::com::Sta::enter().expect("the test runs in an apartment");
        for device in connected().expect("Windows lists This PC") {
            assert!(!device.name().is_empty());
            assert!(IdList::parse(Path::new(&device.parsing_name)).is_ok());
            assert!(!format!("{device:?}").contains("6ac27878"));
        }
    }
}
