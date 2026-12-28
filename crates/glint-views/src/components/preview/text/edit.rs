use super::{Place, Start, TextPreview};
use crate::components::menus::kinds::readable;
use crate::components::preview::quick_look;
use crate::dialogs::{self, Question};
use crate::kit::Editor;
use crate::kit::prelude::*;
use crate::platform::file_dialog;
use crate::{t, theme};
use glint_core::fsx::EditError;
use glint_core::host::async_runtime::spawn_blocking;
use glint_model::entries::{FileEntry, attr};

/// Keep a draft attached to the file it came from, even when the selection changes.
pub(in crate::components::preview) struct Editing {
    view: Entity<TextPreview>,
    place: Place,
}

impl Global for Editing {}

impl Editing {
    pub(in crate::components::preview) fn at(place: Place, cx: &App) -> Option<&Entity<TextPreview>> {
        cx.try_global::<Self>()
            .filter(|edit| edit.place == place)
            .map(|edit| &edit.view)
    }
}

/// Whether a preview has an unsaved draft.
#[must_use]
pub fn editing(cx: &App) -> bool {
    cx.has_global::<Editing>()
}

/// Gives the user a chance to keep a draft before leaving Glint.
pub fn before_quitting(window: &mut Window, cx: &mut App, then: impl Fn(&mut Window, &mut App) + 'static) {
    if let Some(view) = cx.try_global::<Editing>().map(|edit| edit.view.clone()) {
        view.update(cx, |this, cx| this.cancel(window, cx, then));
    } else {
        then(window, cx);
    }
}

fn writable(entry: &FileEntry) -> bool {
    !entry.dir
        && readable(entry)
        && entry.path.is_absolute()
        && entry.path.to_str().is_some()
        && entry.attrs & (attr::READONLY | attr::REPARSE_POINT | attr::LINK | attr::UNREADABLE) == 0
}

impl TextPreview {
    pub(super) fn is_editing(cx: &Context<Self>) -> bool {
        cx.try_global::<Editing>()
            .is_some_and(|edit| edit.view.entity_id() == cx.entity_id())
    }

    pub(in crate::components::preview) fn can_edit_file(entry: &FileEntry, start: &Start, cx: &App) -> bool {
        start.editable.is_some() && !file_dialog::is_one(cx) && !editing(cx) && writable(entry)
    }

    pub(super) fn can_edit(&self, cx: &App) -> bool {
        self.edits.is_some()
            && self.reading.is_none()
            && (!self.room.is_quick_looks() || quick_look::current(cx).is_some())
            && Self::can_edit_file(&self.entry, &self.start, cx)
    }

    pub(super) fn edited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if editing(cx) || self.editor.read(cx).value() == self.start.lines {
            return;
        }
        self.reading = None;
        self.spot.hold(None);
        self.menu = None;
        self.line_box = None;
        self.unseen = None;
        self.search = None;
        self.mark.clear(cx);
        self.marks.clear(cx);
        self.show_wrong(None, window, cx);
        self.editor.update(cx, |editor, cx| {
            editor.set_readonly(false, cx);
            editor.set_context_menu_enabled(true);
            editor.set_searchable(true, cx);
            editor.focus(window, cx);
        });
        let place = if self.room.is_quick_looks() {
            Place::QuickLook
        } else {
            Place::Pane
        };
        cx.set_global(Editing {
            view: cx.entity(),
            place,
        });
        cx.notify();
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>, then: impl Fn(&mut Window, &mut App) + 'static) {
        if !Self::is_editing(cx) {
            return;
        }
        if self.saving.is_some() {
            window.push_notification(Notification::info(t!("Saving…")), cx);
            return;
        }
        if self.editor.read(cx).value() == self.start.lines {
            cx.remove_global::<Editing>();
            then(window, cx);
            return;
        }
        let id = cx.entity_id();
        dialogs::confirm(
            window,
            cx,
            t!("Discard changes?"),
            self.path().into(),
            t!("Discard changes"),
            Question::Danger,
            move |window, cx| {
                if cx
                    .try_global::<Editing>()
                    .is_some_and(|edit| edit.view.entity_id() == id && edit.view.read(cx).saving.is_none())
                {
                    cx.remove_global::<Editing>();
                    then(window, cx);
                }
            },
        );
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(utf8) = self.start.editable else { return };
        if self.saving.is_some() || !Self::is_editing(cx) {
            return;
        }
        let lines = self.editor.read(cx).value();
        if lines == self.start.lines {
            cx.remove_global::<Editing>();
            return;
        }
        self.editor.update(cx, |editor, cx| editor.set_readonly(true, cx));
        let path = self.entry.path.clone();
        let original = self.start.text.clone();
        let ends = self.start.ends;
        let saved = spawn_blocking(move || utf8.save(&path, &original, ends, &lines));
        self.saving = Some(cx.spawn_in(window, async move |this, cx| {
            let error = match saved.await {
                Ok(Ok(())) => None,
                Ok(Err(EditError::Changed)) => Some(t!("The file changed on disk. Your edits are still here.")),
                Ok(Err(error)) => Some(error.to_string().into()),
                Err(error) => Some(error.to_string().into()),
            };
            this.update_in(cx, |this, window, cx| {
                this.saving = None;
                if let Some(error) = error {
                    this.editor.update(cx, |editor, cx| {
                        editor.set_readonly(false, cx);
                        editor.focus(window, cx);
                    });
                    window.push_notification(Notification::error(error).title(t!("Couldn't save the file")), cx);
                    cx.notify();
                } else {
                    cx.remove_global::<Editing>();
                    window.push_notification(
                        Notification::success(t!("Saved {name}", name = this.entry.name.clone())),
                        cx,
                    );
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn edit_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        match key.key.as_str() {
            "s" if key.modifiers == Modifiers::control() => self.save(window, cx),
            "escape" if !key.modifiers.modified() && !event.is_held => self.cancel(window, cx, |_, _| {}),
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn edit_view(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let saving = self.saving.is_some();
        let path: SharedString = self.path().into();
        let title = div()
            .id("text-edit-file")
            .role(Role::Heading)
            .aria_label(path.clone())
            .test_support()
            .text_size(theme::size::XS)
            .font_weight(FontWeight::MEDIUM)
            .truncate()
            .tooltip(move |window, cx| tooltip(path.clone(), window, cx))
            .child(isolate(self.entry.name.clone()));
        let title = row_start()
            .items_center()
            .justify_between()
            .child(title)
            .when(self.room.is_quick_looks(), |row| {
                row.child(
                    super::super::frame::header_action("quick-look", "close", IconName::X, t!("Close"), t!("Close"))
                        .on_click(|_, window, cx| quick_look::close(window, cx)),
                )
            });
        let cancel = Button::new("text-cancel")
            .small()
            .ghost()
            .label(t!("Cancel"))
            .disabled(saving)
            .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx, |_, _| {})));
        let save = Button::new("text-save")
            .small()
            .primary()
            .label(if saving { t!("Saving…") } else { t!("Save") })
            .tooltip("Ctrl+S")
            .disabled(saving)
            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx)));
        let controls = row_start()
            .flex_none()
            .items_center()
            .justify_end()
            .gap(space(1.))
            .child(cancel)
            .child(save);
        col()
            .id("text-editing")
            .test_support()
            .size_full()
            .min_h_0()
            .min_w_0()
            .gap(space(1.))
            .p(space(1.5))
            .on_key_down(cx.listener(Self::edit_key))
            .child(title)
            .child(
                div().flex_1().min_h_0().text_start().child(
                    Editor::new(&self.editor)
                        .readonly(saving)
                        .appearance(false)
                        .bordered(false)
                        .aria_label(self.entry.name.clone())
                        .text_size(rems(0.8125))
                        .size_full(),
                ),
            )
            .child(controls)
    }
}
