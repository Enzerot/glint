//! Browse a camera or phone without turning its opaque shell IDs into filesystem paths.

use super::{refresh_on_f5, show_unless};
use crate::components::preview::picture::{self, Permits, Whole};
use crate::kit::prelude::*;
use crate::platform::pickers::{self, Options};
use crate::{core_bridge, t, theme};
use glint_model::format::{format_count, format_size, plural};
use glint_win::shell::devices::{PortableDevice, PortableItem};
use gpui_kit::{ClickEvent, KeyDownEvent, ObjectFit, RenderImage, ScrollStrategy, UniformListScrollHandle, img};
use std::collections::BTreeSet;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

struct Transfer;

impl Global for Transfer {}

/// Whether the question before quitting must include an import from a portable device.
#[must_use]
pub fn importing(cx: &App) -> bool {
    cx.has_global::<Transfer>()
}

pub(crate) fn open(device: PortableDevice, window: &mut Window, cx: &mut App) {
    let title = SharedString::from(device.name().to_owned());
    let browser = cx.new(|cx| Browser::new(device, cx));
    browser.update(cx, Browser::load);
    show(window, cx, title, browser);
}

fn show(window: &mut Window, cx: &mut App, title: SharedString, view: Entity<Browser>) {
    let weak = view.downgrade();
    show_unless(window, cx, title, px(968.), view, move |cx| {
        weak.upgrade().is_some_and(|v| v.read(cx).busy)
    });
}

#[derive(Default)]
struct Selection {
    files: BTreeSet<usize>,
    cursor: Option<usize>,
    anchor: Option<usize>,
}

impl Selection {
    fn choose(&mut self, items: &[PortableItem], ix: usize, toggle: bool, range: bool) {
        if !toggle {
            self.files.clear();
        }
        self.cursor = Some(ix);
        if range {
            let from = self.anchor.unwrap_or(ix);
            self.files
                .extend((from.min(ix)..=from.max(ix)).filter(|&i| items.get(i).is_some_and(|f| !f.is_folder())));
        } else {
            self.anchor = Some(ix);
            if items.get(ix).is_some_and(|f| !f.is_folder()) && !self.files.insert(ix) {
                self.files.remove(&ix);
            }
        }
    }

    fn all(&mut self, items: &[PortableItem]) {
        self.files = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| (!item.is_folder()).then_some(i))
            .collect();
    }
}

#[derive(Default)]
enum Preview {
    #[default]
    Empty,
    Reading,
    Unavailable,
    Photo(Arc<RenderImage>),
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Self::Photo(image) = self {
            picture::retire(image.clone());
        }
    }
}

struct Browser {
    device: PortableDevice,
    path: Vec<PortableItem>,
    entries: Vec<PortableItem>,
    files: usize,
    loading: bool,
    disconnected: bool,
    listing: Option<Task<()>>,
    selection: Selection,
    preview: Preview,
    reading: Option<Task<()>>,
    permits: Permits,
    busy: bool,
    stop: Arc<AtomicBool>,
    status: Option<SharedString>,
    problem: Option<SharedString>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
}

impl Browser {
    fn new(device: PortableDevice, cx: &mut Context<Self>) -> Self {
        refresh_on_f5(cx, |this, _, cx| this.load(cx));
        Self {
            device,
            path: Vec::new(),
            entries: Vec::new(),
            files: 0,
            loading: false,
            disconnected: false,
            listing: None,
            selection: Selection::default(),
            preview: Preview::Empty,
            reading: None,
            permits: Permits::default(),
            busy: false,
            stop: Arc::default(),
            status: None,
            problem: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle().tab_stop(true),
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.while_loading();
        let device = self.device.clone();
        let folder = self.path.last().cloned();
        self.listing = Some(cx.spawn(async move |this, cx| {
            let entries = cx
                .background_spawn(async move {
                    let mut items = match folder {
                        Some(folder) => folder.items(),
                        None => device.items(),
                    }?;
                    items.sort_by_cached_key(|item| (!item.is_folder(), item.name().to_lowercase()));
                    Ok::<_, io::Error>(items)
                })
                .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                if let Ok(entries) = entries {
                    this.files = entries.iter().filter(|entry| !entry.is_folder()).count();
                    this.entries = entries;
                } else {
                    this.disconnected = true;
                    if let Some(explorer) = crate::explorer::try_explorer(cx) {
                        explorer.update(cx, |explorer, cx| explorer.refresh_drives(cx).detach());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn while_loading(&mut self) {
        self.loading = true;
        self.disconnected = false;
        self.entries.clear();
        self.files = 0;
        self.scroll = UniformListScrollHandle::new();
        self.selection = Selection::default();
        self.preview = Preview::Empty;
        self.reading = None;
        self.status = None;
        self.problem = None;
    }

    fn up(&mut self, cx: &mut Context<Self>) {
        if !self.busy && self.path.pop().is_some() {
            self.load(cx);
        }
    }

    fn choose(&mut self, ix: usize, toggle: bool, range: bool, enter: bool, cx: &mut Context<Self>) {
        let Some(item) = self.entries.get(ix).filter(|_| !self.busy) else {
            return;
        };
        if enter && item.is_folder() {
            self.path.push(item.clone());
            self.load(cx);
            return;
        }
        self.selection.choose(&self.entries, ix, toggle, range);
        self.status = None;
        self.problem = None;
        self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        self.show_photo(cx);
        cx.notify();
    }

    fn show_photo(&mut self, cx: &mut Context<Self>) {
        self.reading = None;
        self.preview = Preview::Empty;
        let Some(item) = self
            .selection
            .cursor
            .and_then(|i| self.entries.get(i))
            .filter(|item| !item.is_folder())
        else {
            return;
        };
        let ext = item
            .name()
            .rsplit_once('.')
            .map_or(String::new(), |(_, ext)| ext.to_ascii_lowercase());
        let raster = matches!(
            ext.as_str(),
            "jpg" | "jpeg" | "jfif" | "png" | "bmp" | "webp" | "gif" | "tif" | "tiff"
        );
        if !raster
            && !matches!(
                ext.as_str(),
                "cr2"
                    | "cr3"
                    | "nef"
                    | "arw"
                    | "dng"
                    | "raf"
                    | "orf"
                    | "rw2"
                    | "heic"
                    | "avif"
                    | "heif"
                    | "mov"
                    | "mp4"
                    | "avi"
                    | "m4v"
                    | "mts"
                    | "m2ts"
                    | "mkv"
            )
        {
            self.preview = Preview::Unavailable;
            return;
        }
        self.preview = Preview::Reading;
        let item = item.clone();
        let renderer = cx.svg_renderer();
        let permits = self.permits.clone();
        self.reading = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(150)).await;
            let permit = permits.take().await;
            let photo = cx
                .background_spawn(async move {
                    if let Ok(pixels) = item.thumbnail(1024) {
                        let image = image::RgbaImage::from_raw(
                            u32::try_from(pixels.width).ok()?,
                            u32::try_from(pixels.height).ok()?,
                            pixels.bgra,
                        )?;
                        return Some(Arc::new(RenderImage::new(vec![image::Frame::new(image)])));
                    }
                    if !raster {
                        return None;
                    }
                    let bytes = item
                        .preview_bytes(glint_model::num::usize_from_u64(picture::MAX_BYTES))
                        .ok()?;
                    let whole = Whole::of(bytes, &ext, renderer, permit)?;
                    whole.in_text(1440., &|| true)
                })
                .await;
            this.update(cx, |this, cx| {
                this.preview = photo.map_or(Preview::Unavailable, Preview::Photo);
                cx.notify();
            })
            .ok();
        }));
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.selection.files.len() == self.files {
            self.selection = Selection::default();
            self.show_photo(cx);
        } else {
            self.selection.all(&self.entries);
        }
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if self.busy || key.modifiers.alt || key.modifiers.platform || key.modifiers.function {
            return;
        }
        if key.modifiers.control {
            if key.key == "a" {
                self.selection.all(&self.entries);
                cx.notify();
                cx.stop_propagation();
            }
            return;
        }
        let current = self.selection.cursor;
        let last = self.entries.len().saturating_sub(1);
        match key.key.as_str() {
            "backspace" => self.up(cx),
            "home" => self.choose(0, false, key.modifiers.shift, false, cx),
            "end" => self.choose(last, false, key.modifiers.shift, false, cx),
            "up" => self.choose(
                current.map_or(last, |i| i.saturating_sub(1)),
                false,
                key.modifiers.shift,
                false,
                cx,
            ),
            "down" => self.choose(
                current.map_or(0, |i| (i + 1).min(last)),
                false,
                key.modifiers.shift,
                false,
                cx,
            ),
            "enter" | "space" if self.focus.is_focused(window) => {
                if let Some(i) = current {
                    self.choose(i, key.key == "space", false, true, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }
}

enum Outcome {
    Copied,
    Skipped(SharedString),
    Stopped,
    Failed(SharedString),
}

fn copy_file(item: &PortableItem, folder: &Path, stop: &AtomicBool) -> Outcome {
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

impl Browser {
    fn import(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.busy || importing(cx) || self.selection.files.is_empty() {
            return;
        }
        let picked = pickers::open_folder(
            Options::new()
                .title(t!("Choose where to import the files").to_string())
                .owner(core_bridge::hwnd_of(window)),
        );
        self.busy = true;
        self.stop = Arc::default();
        self.problem = None;
        self.status = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let folder = pickers::chosen(picked, cx).await;
            this.update(cx, |this, cx| {
                if let Some(folder) = folder {
                    this.copy_selected(folder, cx);
                } else {
                    this.busy = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn copy_selected(&mut self, folder: String, cx: &mut Context<Self>) {
        let selected: Vec<_> = self
            .selection
            .files
            .iter()
            .filter_map(|&i| self.entries.get(i).cloned().map(|item| (i, item)))
            .collect();
        self.reading = None;
        if matches!(self.preview, Preview::Reading) {
            self.preview = Preview::Empty;
        }
        let total = format_count(selected.len());
        self.status = Some(t!(
            "Copying {what} to “{dest}”",
            what = plural(selected.len(), "item"),
            dest = &folder
        ));
        cx.set_global(Transfer);
        cx.notify();
        let stop = self.stop.clone();
        cx.spawn(async move |this, cx| {
            let mut copied = 0;
            for (n, (ix, item)) in selected.into_iter().enumerate() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let destination = folder.clone();
                let cancel = stop.clone();
                let result = cx
                    .background_spawn(async move { copy_file(&item, Path::new(&destination), &cancel) })
                    .await;
                let again = this.update(cx, |this, cx| {
                    match result {
                        Outcome::Copied => {
                            this.selection.files.remove(&ix);
                            copied += 1;
                        }
                        Outcome::Skipped(message) => {
                            this.problem.get_or_insert(message);
                        }
                        Outcome::Failed(message) => {
                            this.problem = Some(message);
                            return false;
                        }
                        Outcome::Stopped => return false,
                    }
                    this.status = Some(format!("{} · {} / {total}", t!("Copying"), format_count(n + 1)).into());
                    cx.notify();
                    true
                });
                if !matches!(again, Ok(true)) {
                    break;
                }
            }
            cx.update(App::remove_global::<Transfer>);
            this.update(cx, |this, cx| {
                let note = t!(
                    "Copied {done} of {total} items to “{dest}”",
                    done = format_count(copied),
                    total = total,
                    dest = folder
                );
                this.status = Some(if stop.load(Ordering::Relaxed) && !this.selection.files.is_empty() {
                    format!("{} · {note}", t!("Stopped")).into()
                } else {
                    note
                });
                this.busy = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn row(&self, ix: usize, t: &theme::Tokens, cx: &Context<Self>) -> Option<AnyElement> {
        let item = self.entries.get(ix)?;
        let name = SharedString::from(item.name().to_owned());
        let selected = self.selection.files.contains(&ix);
        let hovered = if selected { t.selected_hover } else { t.accent };
        let folder = item.is_folder();
        let control = if folder {
            icon(IconName::Folder).text_color(t.folder).size_4().into_any_element()
        } else {
            div()
                .id(("device-check", ix))
                .role(Role::CheckBox)
                .aria_label(name.clone())
                .aria_toggled(if selected { Toggled::True } else { Toggled::False })
                .aria_disabled(self.busy)
                .test_support()
                .flex_none()
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .size_4()
                .rounded(theme::size::RADIUS_SM)
                .border_1()
                .border_color(if selected { t.primary } else { t.input })
                .bg(if selected { t.primary } else { t.field })
                .when(selected, |el| {
                    el.child(icon(IconName::Check).size_3().text_color(t.primary_foreground))
                })
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.choose(ix, true, event.modifiers().shift, false, cx);
                    cx.stop_propagation();
                }))
                .into_any_element()
        };
        Some(
            row_start()
                .id(("device-item", ix))
                .role(Role::Button)
                .aria_label(name.clone())
                .aria_disabled(self.busy)
                .test_support()
                .h(rems(2.25))
                .w_full()
                .items_center()
                .px(space(2.))
                .gap(space(2.))
                .rounded(theme::size::RADIUS_SM)
                .when(selected, |r| r.bg(t.selected))
                .when(self.selection.cursor == Some(ix) && !selected, |r| r.bg(t.accent))
                .when(!self.busy, |r| r.cursor_pointer().hover(move |r| r.bg(hovered)))
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.choose(ix, event.modifiers().control, event.modifiers().shift, true, cx);
                }))
                .child(control)
                .child(div().flex_1().min_w_0().truncate().child(isolate(name)))
                .when(folder, |r| {
                    r.child(icon(forward_icon()).size_4().text_color(t.muted_foreground))
                })
                .when_some(item.size().filter(|_| !folder), |r, bytes| {
                    r.child(
                        div()
                            .flex_none()
                            .text_size(theme::size::XS)
                            .text_color(t.muted_foreground)
                            .child(format_size(bytes)),
                    )
                })
                .into_any_element(),
        )
    }

    fn listing(&self, t: &theme::Tokens, cx: &Context<Self>) -> AnyElement {
        let box_ = col()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .id("device-files")
            .role(Role::List)
            .aria_label(t!("Files"))
            .test_support()
            .track_focus(&self.focus);
        if self.entries.is_empty() {
            let message = if self.loading {
                t!("Loading…")
            } else if self.disconnected {
                t!("Device unavailable. Check the connection and try again.")
            } else {
                t!("This folder is empty")
            };
            return box_
                .items_center()
                .justify_center()
                .gap(space(2.))
                .p(space(3.))
                .when(self.loading, |el| el.child(Spinner::new().color(t.primary)))
                .child(message)
                .when(self.disconnected, |el| {
                    el.child(
                        Button::new("device-retry")
                            .small()
                            .label(t!("Try again"))
                            .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                    )
                })
                .into_any_element();
        }
        let list = uniform_list(
            "device-list",
            self.entries.len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                let colors = theme::tokens(cx);
                range.filter_map(|i| this.row(i, colors, cx)).collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .size_full();
        box_.child(list).vertical_scrollbar(&self.scroll).into_any_element()
    }

    fn preview(&self, t: &theme::Tokens) -> impl IntoElement + use<> {
        let mut area = col()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .justify_center()
            .rounded(theme::size::RADIUS_XL)
            .bg(t.glass)
            .p(space(3.))
            .gap(space(2.))
            .text_color(t.muted_foreground)
            .text_size(theme::size::SM);
        area = match &self.preview {
            Preview::Empty => area.child(t!("Choose a photo to preview it.")),
            Preview::Unavailable => area.child(t!("Preview unavailable. You can still import the file.")),
            Preview::Reading => area.child(Spinner::new().color(t.primary)).child(t!("Loading…")),
            Preview::Photo(image) => area.child(
                div()
                    .id("device-photo")
                    .role(Role::Image)
                    .aria_label(t!("Preview"))
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(img(image.clone()).object_fit(ObjectFit::Contain).size_full()),
            ),
        };
        area.when_some(
            self.selection
                .cursor
                .and_then(|ix| self.entries.get(ix))
                .filter(|item| !item.is_folder()),
            |area, item| area.child(div().truncate().max_w_full().child(isolate(item.name().to_owned()))),
        )
    }

    fn header(&self, t: &theme::Tokens, cx: &Context<Self>) -> impl IntoElement + use<> {
        let path = std::iter::once(self.device.name())
            .chain(self.path.iter().map(PortableItem::name))
            .collect::<Vec<_>>()
            .join("  /  ");
        row_start()
            .items_center()
            .gap(space(2.))
            .child(
                Button::new("device-up")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowUp)
                    .tooltip(t!("Up"))
                    .accessibility_label(t!("Up"))
                    .disabled(self.busy || self.path.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| this.up(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(isolate(path)),
            )
            .child(
                div()
                    .text_color(t.muted_foreground)
                    .child(plural(self.entries.len(), "item")),
            )
            .child(
                Button::new("device-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip(t!("Refresh (F5)"))
                    .accessibility_label(t!("Refresh"))
                    .disabled(self.busy || self.loading)
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
    }

    fn footer(&self, t: &theme::Tokens, cx: &Context<Self>) -> impl IntoElement + use<> {
        let selected = self.selection.files.len();
        let label = if self.files > 0 && self.files == selected {
            t!("Deselect")
        } else {
            t!("Select all")
        };
        row_start()
            .items_center()
            .gap(space(2.))
            .child(
                Button::new("device-select-all")
                    .small()
                    .ghost()
                    .label(label)
                    .disabled(self.busy || self.files == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.select_all(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(theme::size::XS)
                    .text_color(t.muted_foreground)
                    .child(
                        self.status
                            .clone()
                            .unwrap_or_else(|| plural(selected, "selected item").into()),
                    ),
            )
            .when(self.busy, |line| {
                line.child(
                    Button::new("device-stop")
                        .disabled(self.stop.load(Ordering::Relaxed))
                        .label(t!("Stop"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.stop.store(true, Ordering::Relaxed);
                            this.status = Some(t!("Stopping…"));
                            cx.notify();
                        })),
                )
            })
            .when(!self.busy, |line| {
                line.child(
                    Button::new("device-import")
                        .primary()
                        .label(t!("Import…"))
                        .disabled(selected == 0 || importing(cx))
                        .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
                )
            })
    }
}

impl Render for Browser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::tokens(cx);
        let height = (window.viewport_size().height - px(238.)).clamp(px(100.), px(540.));
        col()
            .id("device-browser")
            .role(Role::Group)
            .aria_label(SharedString::from(self.device.name().to_owned()))
            .test_support()
            .gap(space(3.))
            .text_size(theme::size::SM)
            .text_start()
            .on_key_down(cx.listener(Self::key))
            .child(self.header(t, cx))
            .child(
                row_start()
                    .h(height)
                    .items_center()
                    .gap(space(3.))
                    .child(self.listing(t, cx))
                    .child(self.preview(t)),
            )
            .when_some(self.problem.clone(), |el, problem| {
                el.child(div().text_color(t.destructive).truncate().child(problem))
            })
            .child(self.footer(t, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, has_id, settle};

    fn sample() -> Vec<PortableItem> {
        vec![
            PortableItem::fake("DCIM", true),
            PortableItem::fake("Example.A", false),
            PortableItem::fake("Example.B", false),
            PortableItem::fake("Example.C", false),
        ]
    }

    #[test]
    fn files_are_selected_individually_or_in_ranges_without_importing_folders() {
        let entries = sample();
        let mut selection = Selection::default();
        selection.choose(&entries, 1, false, false);
        selection.choose(&entries, 3, true, false);
        assert_eq!(selection.files, BTreeSet::from([1, 3]));
        selection.choose(&entries, 0, false, true);
        assert_eq!(selection.files, BTreeSet::from([1, 2, 3]));
        selection.choose(&entries, 2, true, false);
        assert_eq!(selection.files, BTreeSet::from([1, 3]));
        selection.all(&entries);
        assert_eq!(selection.files, BTreeSet::from([1, 2, 3]));
    }

    #[gpui_kit::test]
    fn the_camera_dialog_selects_files_and_navigation_drops_the_old_preview(cx: &mut TestAppContext) {
        let _guard = testing::lock();
        let mut visual = testing::window(cx);
        let browser = visual.update(|window, cx| {
            let view = cx.new(|cx| {
                let mut browser = Browser::new(PortableDevice::fake("Camera"), cx);
                browser.entries = sample();
                browser.files = 3;
                browser
            });
            show(window, cx, "Camera".into(), view.clone());
            view
        });
        settle(&mut visual, "device list", |cx| has_id(cx, ("device-item", 3usize)));
        testing::click(&mut visual, ("device-item", 1usize));
        assert_eq!(
            browser.read_with(&visual, |v, _| v.selection.files.clone()),
            BTreeSet::from([1])
        );
        testing::click(&mut visual, ("device-check", 3usize));
        assert_eq!(
            browser.read_with(&visual, |v, _| v.selection.files.clone()),
            BTreeSet::from([1, 3])
        );
        testing::click(&mut visual, "device-select-all");
        assert_eq!(browser.read_with(&visual, |v, _| v.selection.files.len()), 3);
        visual.update(|_, cx| {
            browser.update(cx, |v, cx| {
                v.while_loading();
                assert!(v.entries.is_empty() && v.selection.files.is_empty());
                assert!(matches!(v.preview, Preview::Empty));
                v.loading = false;
                v.disconnected = true;
                cx.notify();
            });
        });
        settle(&mut visual, "retry after disconnection", |cx| {
            has_id(cx, "device-retry")
        });
    }
}
