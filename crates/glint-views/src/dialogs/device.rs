//! Import just the selected items of a portable-device tab. Only the destination is a disk path.

use crate::core_bridge;
use crate::kit::prelude::*;
use crate::notices::corner;
use crate::platform::pickers::{self, Options};
use crate::t;
use glint_core::portable_device;
use glint_model::format::{format_count, plural};
use glint_model::paths::is_device;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(crate) struct Transfer(Option<Arc<AtomicBool>>);

impl Global for Transfer {}

/// Whether the question before quitting must include an import from a portable device.
#[must_use]
pub fn importing(cx: &App) -> bool {
    cx.try_global::<Transfer>().is_some_and(|t| t.0.is_some())
}

pub(crate) fn stop(cx: &mut App) {
    if let Some(flag) = cx.try_global::<Transfer>().and_then(|t| t.0.as_ref()) {
        flag.store(true, Ordering::Relaxed);
    }
}

/// Picks a destination and imports the selected device files. The list is fixed before the picker opens.
pub fn import(paths: Vec<PathBuf>, window: &mut Window, cx: &mut App) {
    if paths.is_empty() || !paths.iter().all(|p| is_device(p)) || importing(cx) {
        return;
    }
    let picked = pickers::open_folder(
        Options::new()
            .title(t!("Choose where to import the files").to_string())
            .owner(core_bridge::hwnd_of(window)),
    );
    window
        .spawn(cx, async move |cx| {
            let Some(folder) = pickers::chosen(picked, cx).await else {
                return;
            };
            cx.update(|window, cx| {
                if !importing(cx) && Path::new(&folder).is_absolute() && !is_device(Path::new(&folder)) {
                    run(paths, folder, window, cx);
                }
            })
            .ok();
        })
        .detach();
}

enum Outcome {
    Copied,
    Skipped(SharedString),
    Stopped,
    Failed(SharedString),
}

fn copy_file(source: &Path, folder: &Path, stop: &AtomicBool) -> Outcome {
    if stop.load(Ordering::Relaxed) {
        return Outcome::Stopped;
    }
    let Ok(item) = portable_device::item(source) else {
        return Outcome::Failed(t!("Device unavailable. Check the connection and try again."));
    };
    let Some(name) = item.filename() else {
        return Outcome::Skipped(t!("an entry has the unsafe name “{name}”", name = item.name()));
    };
    match item.copy_until(&folder.join(name), stop) {
        Ok(_) => Outcome::Copied,
        Err(error) if error.kind() == io::ErrorKind::Interrupted && stop.load(Ordering::Relaxed) => Outcome::Stopped,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Outcome::Skipped(t!("“{name}” already exists in this folder.", name = name))
        }
        Err(error) => Outcome::Failed(t!(
            "Couldn't copy {name}: {error}",
            name = name,
            error = error.to_string()
        )),
    }
}

#[derive(Default)]
struct Progress {
    copied: usize,
    problem: Option<SharedString>,
}

impl Progress {
    fn keep_going(&mut self, outcome: Outcome) -> bool {
        match outcome {
            Outcome::Copied => self.copied += 1,
            Outcome::Skipped(message) => {
                self.problem.get_or_insert(message);
            }
            Outcome::Failed(message) => {
                self.problem = Some(message);
                return false;
            }
            Outcome::Stopped => return false,
        }
        true
    }

    fn finish(self, total: usize, folder: &str, stopped: bool) -> Notification {
        let note = t!(
            "Copied {done} of {total} items to “{dest}”",
            done = format_count(self.copied),
            total = format_count(total),
            dest = folder
        );
        if let Some(problem) = self.problem {
            Notification::warning(problem).title(note)
        } else if stopped && self.copied != total {
            Notification::info(note).title(t!("Stopped"))
        } else {
            Notification::success(note)
        }
    }
}

fn working(message: SharedString, flag: Arc<AtomicBool>) -> Notification {
    Notification::info(message).id::<Transfer>().action(move |_, _, _| {
        let stop = flag.clone();
        Button::new("device-stop")
            .disabled(stop.load(Ordering::Relaxed))
            .label(t!("Stop"))
            .on_click(move |_, _, _| stop.store(true, Ordering::Relaxed))
    })
}

fn run(paths: Vec<PathBuf>, folder: String, window: &mut Window, cx: &mut App) {
    let total = paths.len();
    let flag = Arc::new(AtomicBool::new(false));
    cx.set_global(Transfer(Some(flag.clone())));
    let message = t!(
        "Copying {what} to “{dest}”",
        what = plural(total, "item"),
        dest = &folder
    );
    corner::show_under_way(working(message, flag.clone()), window, cx);
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let mut progress = Progress::default();
        let mut last = 0;
        let destination = Arc::<Path>::from(PathBuf::from(&folder));
        for (n, path) in paths.into_iter().enumerate() {
            if flag.load(Ordering::Relaxed) {
                break;
            }
            let target = destination.clone();
            let cancel = flag.clone();
            let result = cx
                .background_spawn(async move { copy_file(&path, &target, &cancel) })
                .await;
            if !progress.keep_going(result) {
                break;
            }
            let percent = (n + 1).saturating_mul(100) / total;
            if percent != last && percent < 100 {
                last = percent;
                handle
                    .update(cx, |_, window, cx| {
                        let note = format!("{} · {} / {}", t!("Copying"), format_count(n + 1), format_count(total));
                        corner::show_under_way(working(note.into(), flag.clone()), window, cx);
                    })
                    .ok();
            }
        }
        cx.update(|cx| cx.set_global(Transfer::default()));
        handle
            .update(cx, |_, window, cx| {
                window.remove_notification::<Transfer>(cx);
                window.push_notification(progress.finish(total, &folder, flag.load(Ordering::Relaxed)), cx);
            })
            .ok();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_names_are_skipped_and_errors_do_not_count_as_copies() {
        let mut report = Progress::default();
        assert!(report.keep_going(Outcome::Copied));
        assert!(report.keep_going(Outcome::Skipped("duplicate".into())));
        assert!(report.keep_going(Outcome::Copied));
        assert_eq!(report.copied, 2);
        assert!(!report.keep_going(Outcome::Failed("disconnected".into())));
        assert_eq!(report.copied, 2);
        assert_eq!(report.problem.as_deref(), Some("disconnected"));
    }

    #[test]
    fn stop_before_the_next_item_never_opens_the_device() {
        let mut report = Progress::default();
        let stop = AtomicBool::new(true);
        let action = copy_file(Path::new(r"wpd:\Camera\IMG.JPG"), Path::new("C:\\"), &stop);
        assert!(!report.keep_going(action));
        assert_eq!(report.copied, 0);
        assert!(report.problem.is_none());
    }
}
