//! Read-only folders backed by Windows Portable Devices. Only the last few listings keep shell IDs,
//! so a thumbnail or an import need not enumerate a camera once per selected picture.

use glint_model::entries::{FileEntry, RawEntry, attr, natural_compare, with_details};
use glint_model::location::Location;
use glint_win::shell::devices::{PortableDevice, PortableItem};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

struct Folder {
    device: u64,
    key: String,
    children: HashMap<String, PortableItem>,
}

static FOLDERS: Mutex<VecDeque<Folder>> = Mutex::new(VecDeque::new());
static LISTING: Mutex<()> = Mutex::new(());
const KEPT_FOLDERS: usize = 12;
const KEPT_ITEMS: usize = 12_000;

fn cached(location: &Location) -> Option<PortableItem> {
    let key = location.lower_key();
    FOLDERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .rev()
        .find_map(|folder| folder.children.get(&key).cloned())
}

fn remember(folder: Folder) {
    let mut cache = FOLDERS.lock().unwrap_or_else(PoisonError::into_inner);
    cache.retain(|old| old.key != folder.key);
    let mut count = folder.children.len() + cache.iter().map(|old| old.children.len()).sum::<usize>();
    while cache.len() >= KEPT_FOLDERS || count > KEPT_ITEMS {
        let Some(old) = cache.pop_front() else { break };
        count -= old.children.len();
    }
    cache.push_back(folder);
}

/// Discards the shell IDs of devices that have gone away.
pub fn retain_devices(devices: &[PortableDevice]) {
    FOLDERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|folder| devices.iter().any(|device| device.id() == folder.device));
}

fn entries(parent: &Location, device: u64, items: Vec<PortableItem>) -> (Vec<FileEntry>, Folder) {
    let mut counts = HashMap::new();
    for item in &items {
        *counts.entry(item.name().to_lowercase()).or_insert(0usize) += 1;
    }
    let mut children = HashMap::with_capacity(items.len());
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let duplicate = counts.get(&item.name().to_lowercase()).is_some_and(|&n| n > 1);
        let path = parent.join_device_item(item.name(), duplicate.then(|| item.id()));
        let raw = RawEntry {
            name: item.name().into(),
            path: Some(path.to_path_buf()),
            dir: item.is_folder(),
            size: item.size().unwrap_or(0),
            modified: item.modified(),
            attrs: attr::READONLY | if item.is_folder() { attr::DIRECTORY } else { 0 },
            origin: None,
        };
        rows.push(with_details(raw, ""));
        children.insert(path.lower_key(), item);
    }
    rows.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| natural_compare(&a.lower, &b.lower)));
    (
        rows,
        Folder {
            device,
            key: parent.lower_key(),
            children,
        },
    )
}

/// # Errors
/// An ordinary filesystem path or an incomplete device address.
fn root_id(location: &Location) -> io::Result<u64> {
    location.device_id().ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

/// # Errors
/// When the root does not match a connected device.
fn connected_root(folder: &Location, device: u64) -> io::Result<PortableDevice> {
    let root = PortableDevice::find(device)?;
    if !Location::device_root(root.name(), device).same(folder) {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(root)
}

/// # Errors
/// When the device is disconnected or the requested folder no longer exists.
fn load(folder: &Location, device: u64, object: Option<&PortableItem>) -> io::Result<Vec<FileEntry>> {
    let items = if let Some(item) = object {
        item.items()?
    } else {
        connected_root(folder, device)?.items()?
    };
    let (rows, page) = entries(folder, device, items);
    remember(page);
    Ok(rows)
}

/// Walks from the nearest known ancestor, including when restoring a tab after a restart.
///
/// # Errors
/// When a folder disappeared or the device can't list it.
fn resolve(location: &Location, device: u64) -> io::Result<PortableItem> {
    let mut missing = Vec::new();
    let mut here = location.clone();
    let mut object = loop {
        if let Some(known) = cached(&here) {
            break Some(known);
        }
        let parent = here.parent();
        if !parent.is_device() {
            break None;
        }
        if parent == here || missing.len() >= 256 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        missing.push(here);
        here = parent;
    };
    for child in missing.into_iter().rev() {
        load(&here, device, object.as_ref())?;
        object = Some(cached(&child).ok_or(io::ErrorKind::NotFound)?);
        here = child;
    }
    object.ok_or_else(|| io::ErrorKind::NotFound.into())
}

/// Reads a device folder on a worker thread. An explicit listing always refreshes its children.
///
/// # Errors
/// When the address is invalid, the device is gone or listing fails.
pub fn list(path: &Path) -> io::Result<Vec<FileEntry>> {
    let location = Location::from_path(path);
    let device = root_id(&location)?;
    let _guard = LISTING.lock().unwrap_or_else(PoisonError::into_inner);
    let folder = location
        .parent()
        .is_device()
        .then(|| resolve(&location, device))
        .transpose()?;
    load(&location, device, folder.as_ref())
}

/// Looks up the shell item for a file or folder on a worker thread.
///
/// # Errors
/// When this isn't an item on a connected portable device.
pub fn item(path: &Path) -> io::Result<PortableItem> {
    let location = Location::from_path(path);
    let device = root_id(&location)?;
    if let Some(found) = cached(&location) {
        return Ok(found);
    }
    let _guard = LISTING.lock().unwrap_or_else(PoisonError::into_inner);
    resolve(&location, device)
}

/// Resolves a typed address on a worker thread.
///
/// # Errors
/// When the path isn't known to a connected device.
pub fn is_dir(path: &Path) -> io::Result<bool> {
    let location = Location::from_path(path);
    let device = root_id(&location)?;
    if !location.parent().is_device() {
        connected_root(&location, device)?;
        return Ok(true);
    }
    Ok(item(path)?.is_folder())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_device_rows_are_read_only_natural_and_addressable() {
        let root = Location::device_root("Camera", 42);
        let (rows, page) = entries(
            &root,
            42,
            vec![
                PortableItem::fake("IMG10.JPG", false),
                PortableItem::fake("IMG2.JPG", false),
                PortableItem::fake("Загрузки", true),
            ],
        );
        assert_eq!(
            rows.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(),
            ["Загрузки", "IMG2.JPG", "IMG10.JPG"]
        );
        assert!(rows[0].dir);
        assert_eq!(rows[1].ext(), "jpg");
        for entry in rows {
            assert_ne!(entry.attrs & attr::READONLY, 0);
            let address = Location::from_path(entry.path);
            assert_eq!(address.parent(), root);
            assert_eq!(page.children[&address.lower_key()].name(), entry.name);
        }
    }

    #[test]
    fn portable_device_never_falls_back_to_disk() {
        assert!(list(Path::new("C:\\")).is_err());
        assert!(item(Path::new("file.jpg")).is_err());
    }

    #[test]
    #[ignore = "needs a connected camera with a DCIM folder, reads one thumbnail"]
    fn portable_device_restores_a_nested_camera_tab_without_a_cached_listing() {
        glint_win::com::sta();
        let camera = glint_win::shell::devices::connected()
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let root = Location::device_root(camera.name(), camera.id());
        let folders = |path: &Path| list(path).unwrap().into_iter().filter(|e| e.dir);
        let card = folders(&root.to_path_buf()).next().unwrap();
        let dcim = folders(&card.path)
            .find(|e| e.name.eq_ignore_ascii_case("dcim"))
            .unwrap();
        let album = folders(&dcim.path).next().unwrap();
        let files = list(&album.path).unwrap();
        let picture = files.iter().find(|entry| entry.ext() == "jpg").unwrap();
        assert_eq!(Location::from_path(&picture.path).parent().to_path_buf(), album.path);
        retain_devices(&[]);
        assert!(is_dir(&album.path).unwrap());
        assert!(!is_dir(&picture.path).unwrap());
        let live = item(&picture.path).unwrap();
        assert_eq!(live.size().unwrap_or(0), picture.size);
        assert!(live.thumbnail(128).is_ok());
    }
}
