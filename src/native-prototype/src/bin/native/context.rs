use std::{collections::BTreeSet, ops::Range};

use eframe::egui::{
    self,
    text::{CCursor, CCursorRange},
};

#[path = "spelling.rs"]
pub mod spelling;

pub fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new()
        .ok()?
        .get_text()
        .ok()
        .filter(|text| text.len() <= 1024 * 1024)
}

fn popup_id(response: &egui::Response) -> egui::Id {
    response.id.with("lira-context-menu")
}

pub fn requested(ui: &egui::Ui, response: &egui::Response) -> bool {
    use egui::accesskit::Action;
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.add_action(Action::ShowContextMenu));
    let pointer = response.secondary_clicked()
        || (response.contains_pointer() && ui.input(|input| input.pointer.secondary_clicked()));
    if pointer {
        let time = ui.input(|input| input.time);
        let claimed = ui.ctx().data_mut(|data| {
            data.get_temp::<(f64, egui::Id)>(egui::Id::new("lira-context-target"))
        });
        if claimed.is_some_and(|(frame, id)| frame == time && id != response.id) {
            return false;
        }
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new("lira-context-target"), (time, response.id))
        });
    }
    pointer
        || ui.input(|input| {
            input
                .accesskit_action_requests(response.id, Action::ShowContextMenu)
                .next()
                .is_some()
        })
        || (response.has_focus()
            && ui.input_mut(|input| {
                input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)
                    || input.consume_key(egui::Modifiers::NONE, egui::Key::F10)
            }))
}

pub fn show<R>(
    ui: &egui::Ui,
    response: &egui::Response,
    opening: bool,
    content: impl FnOnce(&mut egui::Ui) -> R,
) {
    let id = popup_id(response);
    if opening {
        let position = if ui.input(|input| input.pointer.secondary_clicked()) {
            ui.input(|input| input.pointer.interact_pos())
                .unwrap_or(response.rect.left_bottom())
        } else {
            response.rect.left_bottom()
        };
        ui.ctx()
            .data_mut(|data| data.insert_temp(id.with("position"), position));
        egui::Popup::open_id(ui.ctx(), id);
    }
    let position = ui
        .ctx()
        .data_mut(|data| data.get_temp::<egui::Pos2>(id.with("position")))
        .unwrap_or(response.rect.left_bottom());
    egui::Popup::menu(response)
        .id(id)
        .open_memory(if opening {
            Some(egui::containers::SetOpenCommand::Bool(true))
        } else if response.clicked() {
            Some(egui::containers::SetOpenCommand::Bool(false))
        } else {
            None
        })
        .at_position(position)
        .show(|ui| {
            ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
                node.set_role(egui::accesskit::Role::Menu);
                node.set_label("Menu de contexto");
            });
            content(ui)
        });
}

pub fn menu<R>(ui: &egui::Ui, response: &egui::Response, content: impl FnOnce(&mut egui::Ui) -> R) {
    let opening = requested(ui, response);
    show(ui, response, opening, content);
}

pub fn close(ui: &mut egui::Ui) {
    let time = ui.input(|input| input.time);
    ui.ctx()
        .data_mut(|data| data.insert_temp(egui::Id::new("lira-context-action"), time));
    ui.close();
}

pub fn blocks_send(ctx: &egui::Context) -> bool {
    egui::Popup::is_any_open(ctx)
        || ctx.data_mut(|data| data.get_temp::<f64>(egui::Id::new("lira-context-action")))
            == Some(ctx.input(|input| input.time))
}

#[derive(Clone)]
struct EditMenu {
    text: String,
    selection: CCursorRange,
    word: Option<Range<usize>>,
    suggestions: Vec<String>,
}

fn settings_id() -> egui::Id {
    egui::Id::new("lira-spelling-enabled")
}
fn ignored(ctx: &egui::Context) -> BTreeSet<String> {
    ctx.data_mut(|data| data.get_temp(egui::Id::new("lira-spelling-ignored")))
        .unwrap_or_default()
}

pub fn enabled(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| data.get_persisted(settings_id()))
        .unwrap_or(true)
}

fn normalized(text: &str, multiline: bool) -> String {
    if multiline {
        text.to_owned()
    } else {
        text.replace(['\r', '\n'], " ")
    }
}

fn replace(text: &mut String, range: Range<usize>, replacement: &str) -> CCursorRange {
    let character = range.start.min(text.chars().count());
    let start = text
        .char_indices()
        .nth(range.start)
        .map_or(text.len(), |(index, _)| index);
    let end = text
        .char_indices()
        .nth(range.end)
        .map_or(text.len(), |(index, _)| index);
    text.replace_range(start..end.max(start), replacement);
    CCursorRange::one(CCursor::new(character + replacement.chars().count()))
}

pub fn edit(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut String,
    multiline: bool,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> egui::Response {
    edit_with_clipboard(ui, name, value, multiline, configure, clipboard_text)
}

fn edit_with_clipboard(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut String,
    multiline: bool,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
    read_clipboard: impl FnOnce() -> Option<String>,
) -> egui::Response {
    use egui::accesskit::{Action, ActionData};
    let id = ui.make_persistent_id(name);
    let spellcheck = matches!(name, "Mensagem" | "Descrição");
    if let Some(text) = ui.input(|input| {
        input
            .accesskit_action_requests(id, Action::SetValue)
            .filter_map(|request| match &request.data {
                Some(ActionData::Value(text)) => Some(text.to_string()),
                _ => None,
            })
            .last()
    }) {
        *value = normalized(&text, multiline);
    }
    let editor = if multiline {
        egui::TextEdit::multiline(value)
    } else {
        egui::TextEdit::singleline(value)
    };
    let active_spelling = spellcheck && enabled(ui.ctx()) && spelling::ready();
    let ignore = ignored(ui.ctx());
    let mut layout = |ui: &egui::Ui, text: &dyn egui::TextBuffer, width: f32| {
        let text = text.as_str();
        let mut job = egui::text::LayoutJob::default();
        let font_id = egui::TextStyle::Monospace.resolve(ui.style());
        let color = ui.visuals().text_color();
        let mut offset = 0;
        for word in spelling::words(text).into_iter().take(160) {
            let content = spelling::slice(text, word.clone());
            if ignore.contains(&content.to_lowercase()) || spelling::correct(content) {
                continue;
            }
            job.append(
                spelling::slice(text, offset..word.start),
                0.0,
                egui::TextFormat {
                    font_id: font_id.clone(),
                    color,
                    ..Default::default()
                },
            );
            job.append(
                content,
                0.0,
                egui::TextFormat {
                    font_id: font_id.clone(),
                    color,
                    underline: egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(230, 90, 100)),
                    ..Default::default()
                },
            );
            offset = word.end;
        }
        job.append(
            spelling::slice(text, offset..text.chars().count()),
            0.0,
            egui::TextFormat {
                font_id,
                color,
                ..Default::default()
            },
        );
        job.wrap.max_width = width;
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    };
    let mut editor = configure(editor.id(id));
    if active_spelling {
        editor = editor.layouter(&mut layout);
    }
    let output = editor.show(ui);
    let mut state = output.state;
    let mut response = output.response.response;
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_label(name);
        node.add_action(Action::SetValue);
    });
    let opening = requested(ui, &response);
    let cursor = output
        .cursor_range
        .unwrap_or_else(|| CCursorRange::one(CCursor::new(value.chars().count())));
    if opening {
        let index = if response.secondary_clicked() {
            response
                .interact_pointer_pos()
                .map(|pos| output.galley.cursor_from_pos(pos - output.galley_pos).index)
                .unwrap_or(cursor.primary.index)
        } else {
            cursor.primary.index
        };
        let range = cursor.as_sorted_char_range();
        let selection = if !range.is_empty() && range.start <= index && index <= range.end {
            cursor
        } else {
            CCursorRange::one(CCursor::new(index.min(value.chars().count())))
        };
        let word = spellcheck
            .then(|| spelling::word_at(value, index))
            .flatten();
        let suggestions = word
            .as_ref()
            .map(|word| spelling::suggestions(spelling::slice(value, word.clone())))
            .unwrap_or_default();
        ui.ctx().data_mut(|data| {
            data.insert_temp(
                id.with("edit-menu"),
                EditMenu {
                    text: value.clone(),
                    selection,
                    word,
                    suggestions,
                },
            )
        });
    }
    let menu_response = response.clone();
    show(ui, &menu_response, opening, |ui| {
        let Some(menu) = ui
            .ctx()
            .data_mut(|data| data.get_temp::<EditMenu>(id.with("edit-menu")))
        else {
            return;
        };
        if menu.text != *value {
            ui.close();
            return;
        }
        let selected = menu.selection.as_sorted_char_range();
        // The clicked word/caret is a menu target. Undo compares against the
        // editor's actual cursor, including its selection, rather than that target.
        let before = (cursor, value.clone());
        let mut next_cursor = menu.selection;
        let mut undoer = state.undoer();
        let mut edited = false;
        let mut history = false;
        if ui
            .add_enabled(undoer.has_undo(&before), egui::Button::new("Desfazer"))
            .clicked()
        {
            if let Some((cursor, text)) = undoer.undo(&before).cloned() {
                *value = text;
                next_cursor = cursor;
                edited = true;
                history = true;
            }
            close(ui);
        }
        if ui
            .add_enabled(undoer.has_redo(&before), egui::Button::new("Refazer"))
            .clicked()
        {
            if let Some((cursor, text)) = undoer.redo(&before).cloned() {
                *value = text;
                next_cursor = cursor;
                edited = true;
                history = true;
            }
            close(ui);
        }
        ui.separator();
        if ui
            .add_enabled(!selected.is_empty(), egui::Button::new("Recortar"))
            .clicked()
        {
            ui.ctx()
                .copy_text(spelling::slice(value, selected.clone()).to_owned());
            next_cursor = replace(value, selected.clone(), "");
            edited = true;
            close(ui);
        }
        if ui
            .add_enabled(!selected.is_empty(), egui::Button::new("Copiar"))
            .clicked()
        {
            ui.ctx()
                .copy_text(spelling::slice(value, selected.clone()).to_owned());
            close(ui);
        }
        let clipboard = read_clipboard();
        if ui
            .add_enabled(clipboard.is_some(), egui::Button::new("Colar"))
            .clicked()
        {
            if let Some(text) = clipboard {
                next_cursor = replace(value, selected, &normalized(&text, multiline));
                edited = true;
            }
            close(ui);
        }
        if ui
            .add_enabled(!value.is_empty(), egui::Button::new("Selecionar tudo"))
            .clicked()
        {
            next_cursor = CCursorRange::two(CCursor::new(0), CCursor::new(value.chars().count()));
            state.cursor.set_char_range(Some(next_cursor));
            state.clone().store(ui.ctx(), id);
            response.request_focus();
            close(ui);
        }
        if spellcheck {
            ui.separator();
            ui.label("Ortografia · Português (Brasil)");
            let mut enabled = enabled(ui.ctx());
            if ui.checkbox(&mut enabled, "Verificar ortografia").changed() {
                ui.ctx()
                    .data_mut(|data| data.insert_persisted(settings_id(), enabled));
                close(ui);
            }
            if enabled {
                if spelling::failed() {
                    ui.label("Dicionário indisponível");
                } else if !spelling::ready() {
                    ui.label("Carregando dicionário…");
                } else if let Some(word) = menu.word {
                    let original = spelling::slice(value, word.clone()).to_owned();
                    if !ignore.contains(&original.to_lowercase()) && !spelling::correct(&original) {
                        ui.label(format!("Sugestões para “{original}”"));
                        for suggestion in &menu.suggestions {
                            if ui.button(suggestion).clicked() {
                                next_cursor = replace(value, word.clone(), suggestion);
                                edited = true;
                                close(ui);
                            }
                        }
                        if menu.suggestions.is_empty() {
                            ui.label("Sem sugestões");
                        }
                        if ui.button("Ignorar palavra nesta sessão").clicked() {
                            let mut ignored = ignored(ui.ctx());
                            ignored.insert(original.to_lowercase());
                            ui.ctx().data_mut(|data| {
                                data.insert_temp(egui::Id::new("lira-spelling-ignored"), ignored)
                            });
                            close(ui);
                        }
                    }
                }
            }
        }
        if edited {
            if !history {
                undoer.add_undo(&before);
                undoer.add_undo(&(next_cursor, value.clone()));
            }
            state.set_undoer(undoer);
            state.cursor.set_char_range(Some(next_cursor));
            state.clone().store(ui.ctx(), id);
            response.request_focus();
            response.mark_changed();
        }
    });
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_context_can_reopen_after_paste_select_unicode_and_cut_without_os_clipboard() {
        use egui::accesskit::{Action, ActionRequest, NodeId};
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut value = String::new();
        let mut frame = |events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 600.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        edit_with_clipboard(
                            ui,
                            "Texto",
                            &mut value,
                            false,
                            |edit| edit.desired_width(500.0),
                            || Some("Olá, você".into()),
                        );
                    });
                },
            )
        };
        let node = |output: &egui::FullOutput, label: &str| -> NodeId {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label) && !node.is_disabled())
                .unwrap_or_else(|| {
                    panic!(
                        "Enabled control absent: {label}; tree: {:?}",
                        output
                            .platform_output
                            .accesskit_update
                            .as_ref()
                            .unwrap()
                            .nodes
                            .iter()
                            .map(|(_, node)| (node.label(), node.is_disabled()))
                            .collect::<Vec<_>>()
                    )
                })
                .0
        };
        let invoke = |target, action| {
            egui::Event::AccessKitActionRequest(ActionRequest {
                action,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: target,
                data: None,
            })
        };
        let output = frame(vec![]);
        let editor = node(&output, "Texto");
        let _ = frame(vec![invoke(editor, Action::ShowContextMenu)]);
        let output = frame(vec![]);
        let _ = node(&output, "Menu de contexto");
        let paste = node(&output, "Colar");
        let _ = frame(vec![invoke(paste, Action::Click)]);
        let _ = frame(vec![invoke(editor, Action::ShowContextMenu)]);
        let output = frame(vec![]);
        let select = node(&output, "Selecionar tudo");
        let _ = frame(vec![invoke(select, Action::Click)]);
        let _ = frame(vec![invoke(editor, Action::ShowContextMenu)]);
        let output = frame(vec![]);
        let cut = node(&output, "Recortar");
        let output = frame(vec![invoke(cut, Action::Click)]);
        assert!(output.platform_output.commands.iter().any(
            |command| matches!(command, egui::OutputCommand::CopyText(text) if text == "Olá, você")
        ));
        drop(frame);
        assert!(value.is_empty());
    }
    #[test]
    fn focused_components_open_context_actions_with_f10() {
        let ctx = egui::Context::default();
        let draw = |ui: &mut egui::Ui, focus: bool, opened: &mut bool| {
            egui::CentralPanel::default().show_inside(ui, |ui| {
                let response = ui.button("Grupo");
                if focus {
                    response.request_focus();
                }
                *opened = requested(ui, &response);
            });
        };
        let mut opened = false;
        let _ = ctx.run_ui(Default::default(), |ui| draw(ui, true, &mut opened));
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::F10,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |ui| draw(ui, false, &mut opened));
        assert!(opened);
    }

    #[test]
    fn unicode_editing_replaces_only_the_selected_characters() {
        let mut text = "Olá, você".to_owned();
        let cursor = replace(&mut text, 5..9, "amigo");
        assert_eq!(text, "Olá, amigo");
        assert_eq!(cursor.primary.index, 10);
        assert_eq!(normalized("a\r\nb", false), "a  b");
    }
}
