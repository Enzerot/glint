use crate::fsx::{Transient, patiently, temp_beside, tidy};
use glint_model::entries::attr;
use glint_model::lines::LineEnds;
use glint_win::files;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use windows::Win32::Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT;
use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ};

/// A text preview that can be written back byte for byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Utf8 {
    /// No byte order mark.
    Plain,
    /// The file starts with a UTF-8 byte order mark.
    WithBom,
}

/// Why an edit could not replace the file.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
    /// The original bytes or file attributes no longer match.
    #[error("The file changed on disk")]
    Changed,
    /// The file could not be read, written or replaced.
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl Transient for EditError {
    fn is_transient(&self) -> bool {
        matches!(self, Self::Io(error) if error.is_transient())
    }
}

const BOM: &[u8] = b"\xef\xbb\xbf";

impl Utf8 {
    pub(super) fn of(bytes: &[u8], text: &str, encoding: &str, truncated: bool) -> Option<Self> {
        if truncated || !encoding.eq_ignore_ascii_case("utf-8") || text.contains('\0') {
            return None;
        }
        if bytes == text.as_bytes() {
            Some(Self::Plain)
        } else if bytes.strip_prefix(BOM) == Some(text.as_bytes()) {
            Some(Self::WithBom)
        } else {
            None
        }
    }

    /// Saves the edited lines with the original line endings and byte order mark.
    ///
    /// # Errors
    ///
    /// When the file changed, the line endings are ambiguous, or writing or replacing the file fails.
    pub fn save(self, path: &Path, original: &str, ends: Option<LineEnds>, lines: &str) -> Result<(), EditError> {
        let lines = lines.replace("\r\n", "\n");
        if lines.contains(['\r', '\0']) {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        let text = match ends {
            Some(LineEnds::Mixed) => return Err(io::Error::from(io::ErrorKind::InvalidData).into()),
            Some(LineEnds::CrLf) => lines.replace('\n', "\r\n"),
            Some(LineEnds::Cr) => lines.replace('\n', "\r"),
            Some(LineEnds::Lf) | None => lines,
        };
        let file = patiently(|| open_original(path))?;
        let limit = original.len() + BOM.len() + 1;
        let mut bytes = Vec::new();
        (&file).take(limit as u64).read_to_end(&mut bytes)?;
        if Self::of(&bytes, original, "UTF-8", false) != Some(self) {
            return Err(EditError::Changed);
        }
        replace_checked(path, &file, |file| {
            if self == Self::WithBom {
                file.write_all(BOM)?;
            }
            file.write_all(text.as_bytes())
        })
    }
}

/// Holds off writers until the replacement, while still sharing deletion for Windows' swap.
///
/// # Errors
///
/// When the original can't be opened, is read-only, or is a link or a device.
fn open_original(path: &Path) -> Result<File, EditError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.file_attributes() & (attr::READONLY | attr::REPARSE_POINT) != 0
        || !files::is_on_disk(&file)
        || files::links(&file)? != 1
    {
        return Err(EditError::Changed);
    }
    Ok(file)
}

/// Writes the edit beside the file and checks its identity again on every attempt at replacing it.
///
/// # Errors
///
/// When the path no longer names the original or the edit can't be written and swapped in.
fn replace_checked(
    path: &Path,
    original: &File,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), EditError> {
    let id = files::long_identity(original)?;
    let (temp, mut file) = temp_beside(path)?;
    let written = write(&mut file).and_then(|()| file.sync_all());
    drop(file);
    let result = written.map_err(EditError::from).and_then(|()| {
        patiently(|| {
            let current = open_original(path)?;
            if id.file_id == 0 || files::long_identity(&current)? != id {
                return Err(EditError::Changed);
            }
            match files::replace(path, &temp) {
                Err(error) if error.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT.0.cast_signed()) => {
                    files::move_no_replace(&temp, path)?;
                }
                other => other?,
            }
            Ok(())
        })
    });
    if result.is_err() {
        tidy(std::fs::remove_file(temp));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::text_preview::{decode_text, decode_text_as};
    use crate::testing::Scratch;
    use glint_model::lines::FirstLines;
    use std::fs;

    #[test]
    fn only_complete_lossless_utf8_can_be_edited() {
        assert_eq!(decode_text(b"", false).utf8, Some(Utf8::Plain));
        assert_eq!(decode_text(b"\xef\xbb\xbftext", false).utf8, Some(Utf8::WithBom));
        assert_eq!(decode_text(b"prefix", true).utf8, None);
        assert_eq!(decode_text(b"\xef\xbb\xbf\xff", false).utf8, None);
        assert_eq!(decode_text(b"\xff\xfeA\0", false).utf8, None);
        assert_eq!(decode_text(b"\xef\xbb\xbfA\0B", false).utf8, None);
        assert_eq!(decode_text_as(b"\xff", false, Some("UTF-8")).utf8, None);
        assert_eq!(decode_text_as(b"abc", false, Some("windows-1251")).utf8, None);
    }

    #[test]
    fn saving_keeps_the_mark_line_endings_and_last_newline_as_edited() {
        let scratch = Scratch::new("edit-text");
        let path = scratch.path().join("test.txt");
        for mark in ["", "\u{feff}"] {
            for end in ["\r\n", "\n", "\r"] {
                let original = format!("{mark}first{end}second");
                fs::write(&path, &original).unwrap();
                let read = decode_text(original.as_bytes(), false);
                let ends = FirstLines::of(&read.text, 10, false).ends;
                read.utf8
                    .unwrap()
                    .save(&path, &read.text, ends, "раз\r\nдва\n")
                    .unwrap();
                assert_eq!(fs::read_to_string(&path).unwrap(), format!("{mark}раз{end}два{end}"));
            }
        }
    }

    #[test]
    fn saving_never_recreates_a_missing_file_or_overwrites_changed_bytes() {
        let scratch = Scratch::new("edit-conflict");
        let path = scratch.path().join("test.txt");
        let save = || Utf8::Plain.save(&path, "first", None, "my edits");
        assert!(save().is_err());
        assert!(!path.exists());
        for external in ["other", "first!", "\u{feff}first", ""] {
            fs::write(&path, external).unwrap();
            assert!(matches!(save(), Err(EditError::Changed)));
            assert_eq!(fs::read_to_string(&path).unwrap(), external);
            assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn moving_or_replacing_a_file_while_the_temp_is_written_aborts_the_edit() {
        let scratch = Scratch::new("edit-moved");
        let path = scratch.path().join("test.txt");
        for replaced in [false, true] {
            let moved = scratch.path().join(format!("moved-{replaced}.txt"));
            fs::write(&path, "old").unwrap();
            let original = open_original(&path).unwrap();
            let result = replace_checked(&path, &original, |temp| {
                fs::rename(&path, &moved)?;
                if replaced {
                    fs::write(&path, "another file")?;
                }
                temp.write_all(b"draft")
            });
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(moved).unwrap(), "old");
            if replaced {
                assert_eq!(fs::read_to_string(&path).unwrap(), "another file");
            } else {
                assert!(!path.exists());
            }
        }
    }
}
