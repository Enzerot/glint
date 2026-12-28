//! Virtual addresses keep the device id out of the displayed name. A second id on a child
//! distinguishes siblings with the same name; ordinary components stay readable.

use super::{Crumb, Location};
use crate::paths;
use std::fmt::Write as _;

fn component(name: &str, id: Option<u64>) -> String {
    let mut part = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '\\' | '/' | '%' | '~' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
            || c.is_control()
            || (c == '.' && matches!(name, "." | ".."))
        {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                let _ = write!(part, "%{byte:02X}");
            }
        } else {
            part.push(c);
        }
    }
    if part.is_empty() {
        part.push('~');
    }
    if let Some(id) = id {
        let _ = write!(part, "~{id:016x}");
    }
    part
}

fn identified(part: &str) -> Option<(&str, u64)> {
    let (name, id) = part.rsplit_once('~')?;
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((name, u64::from_str_radix(id, 16).ok()?))
}

pub(super) fn label(part: &str) -> String {
    let name = identified(part).map_or(part, |(name, _)| name);
    String::from_utf8(paths::percent_decode(name)).unwrap_or_else(|_| name.to_string())
}

impl Location {
    /// A connected camera, phone or other portable device as shown under This PC.
    #[must_use]
    pub fn device_root(name: &str, id: u64) -> Self {
        Self::Device(format!("wpd:\\{}", component(name, Some(id))).into())
    }

    /// Whether this is a portable device or an item in it.
    #[must_use]
    pub fn is_device(&self) -> bool {
        matches!(self, Self::Device(_))
    }

    /// The id of the device that owns this address, at any depth.
    #[must_use]
    pub fn device_id(&self) -> Option<u64> {
        let Self::Device(path) = self else { return None };
        let root = path.to_str()?.get(5..)?.split(['\\', '/']).next()?;
        identified(root).map(|(_, id)| id)
    }

    /// A child named by its display name and, for duplicate names, a distinguishing id.
    #[must_use]
    pub fn join_device_item(&self, name: &str, disambiguator: Option<u64>) -> Self {
        let child = component(name, disambiguator);
        Self::from_path(paths::join_path(&self.text(), &child))
    }

    pub(super) fn device_crumbs(&self) -> Vec<Crumb> {
        let mut trail = Vec::new();
        let mut location = self.clone();
        while location.is_device() {
            let parent = location.parent();
            trail.push(Crumb {
                name: location.base_name().into_owned(),
                location,
            });
            location = parent;
        }
        trail.reverse();
        trail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_address_round_trips_without_becoming_a_local_or_archive_path() {
        let camera = Location::device_root("Photo Camera", 42);
        assert_eq!(camera.text(), r"wpd:\Photo Camera~000000000000002a");
        assert!(camera.is_root());
        assert!(camera.parent().is_this_pc());
        let storage = camera.join("Карта памяти");
        let folder = storage.join("photos.zip");
        assert!(!folder.is_root());
        assert!(!folder.is_folder_path());
        assert!(!folder.in_archive_path());
        assert!(!paths::in_archive_path(&folder.text()));
        assert_eq!(folder.device_id(), Some(42));
        assert_eq!(folder.parent(), storage);
        assert_eq!(folder.parent().parent(), camera);
        assert_eq!(folder, Location::parse(&folder.text()));
        assert_eq!(folder, Location::from_map_key(&folder.map_key()));
        let json = serde_json::to_string(&folder).unwrap();
        assert_eq!(serde_json::from_str::<Location>(&json).unwrap(), folder);
        let crumbs = folder.crumbs();
        assert_eq!(
            crumbs.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["Photo Camera", "Карта памяти", "photos.zip"]
        );
        assert_eq!(crumbs[0].location, camera);
        assert_eq!(crumbs[1].location, storage);
        assert_eq!(crumbs[2].location, folder);
    }

    #[test]
    fn device_names_never_change_the_address_hierarchy() {
        let root = Location::device_root("Photo/Phone ~ 100%", u64::MAX);
        assert_eq!(root.base_name(), "Photo/Phone ~ 100%");
        assert_ne!(root, Location::device_root("Photo/Phone ~ 100%", 0));
        for name in [".", "..", r"F:\code", "a/b", "~1234567890abcdef", "100%2F", "café\n"] {
            let a = root.join_device_item(name, Some(1));
            let b = root.join_device_item(name, Some(2));
            assert!(!a.same(&b));
            assert_eq!(a.parent(), root);
            assert_eq!(a.base_name(), name);
            assert_eq!(a.device_id(), Some(u64::MAX));
            assert_eq!(a.crumbs().len(), 2);
            assert_eq!(root.join(name).base_name(), name);
        }
        assert_eq!(Location::parse(r"wpd:\missing\DCIM").device_id(), None);
        assert_eq!(Location::parse(r"C:\folder~0000000000000001").device_id(), None);
    }
}
