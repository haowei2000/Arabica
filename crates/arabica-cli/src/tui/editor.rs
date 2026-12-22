use super::*;

pub(super) fn handle_editor(app: &mut App, event: InputEvent) -> EditorAction {
    if let InputEvent::Key(key) = &event {
        if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            app.vertical_column = None;
        }
    } else {
        app.vertical_column = None;
    }
    match event {
        InputEvent::Paste(text) => {
            app.insert(&text);
            EditorAction::None
        }
        InputEvent::Key(key) if key.kind == KeyEventKind::Press => handle_key(app, key),
        _ => EditorAction::None,
    }
}

fn handle_key(app: &mut App, key: KeyEvent) -> EditorAction {
    let KeyEvent {
        code, modifiers, ..
    } = key;
    let control = modifiers.contains(KeyModifiers::CONTROL);
    let shift = modifiers.contains(KeyModifiers::SHIFT);
    match code {
        KeyCode::Char('o') if modifiers == KeyModifiers::CONTROL => app.verbose = !app.verbose,
        KeyCode::Char('t') if modifiers == KeyModifiers::CONTROL => {
            app.show_thinking = !app.show_thinking;
            if !app.show_thinking {
                app.live_reasoning.clear();
            }
        }
        KeyCode::Char('c' | 'd') if control && app.input.is_empty() => return EditorAction::Exit,
        KeyCode::Char('c') if control => {
            app.input.clear();
            app.cursor = 0;
            app.refresh_completion();
        }
        KeyCode::Char('d') if control => app.delete(),
        KeyCode::Char('a') if control => edit_line(app, LineEdit::Home),
        KeyCode::Char('e') if control => edit_line(app, LineEdit::End),
        KeyCode::Char('u') if control => edit_line(app, LineEdit::DeleteToStart),
        KeyCode::Char('k') if control => edit_line(app, LineEdit::DeleteToEnd),
        KeyCode::Char('w') | KeyCode::Backspace if control => move_word_left(app, true),
        KeyCode::Left if control => move_word_left(app, false),
        KeyCode::Right if control => {
            let cursor = app.cursor.min(app.input.len());
            let after = &app.input[cursor..];
            let rest = after.trim_start();
            let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
            app.cursor = cursor + (after.len() - rest.len()) + word;
            app.refresh_completion();
        }
        KeyCode::Up | KeyCode::Down => move_vertical(app, code == KeyCode::Up),
        KeyCode::Enter | KeyCode::Tab
            if !shift
                && !control
                && app.completion.as_ref().is_some_and(|completion| {
                    code == KeyCode::Tab || !completion.token_is_complete(&app.input)
                }) =>
        {
            app.apply_completion()
        }
        KeyCode::Enter if shift || modifiers.contains(KeyModifiers::ALT) => app.insert("\n"),
        // Ctrl+J also works on terminals without keyboard protocol support.
        KeyCode::Char('j') if modifiers == KeyModifiers::CONTROL => app.insert("\n"),
        KeyCode::Enter => {
            let text = app.take_input();
            app.completion = None;
            return EditorAction::Submit(text);
        }
        KeyCode::Backspace => app.backspace(),
        KeyCode::Delete => app.delete(),
        KeyCode::Left | KeyCode::Right => {
            let cursor = app.cursor.min(app.input.len());
            app.cursor = if code == KeyCode::Left {
                app.input[..cursor]
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(index, _)| index)
            } else {
                cursor
                    + app.input[cursor..]
                        .graphemes(true)
                        .next()
                        .map_or(0, str::len)
            };
            app.refresh_completion();
        }
        KeyCode::Home => edit_line(app, LineEdit::Home),
        KeyCode::End => edit_line(app, LineEdit::End),
        KeyCode::Char(ch) if !control && !modifiers.contains(KeyModifiers::ALT) => {
            app.insert(&ch.to_string())
        }
        _ => {}
    }
    EditorAction::None
}

fn move_vertical(app: &mut App, up: bool) {
    if let Some(completion) = app.completion.as_mut() {
        completion.selected = if up {
            completion.selected.saturating_sub(1)
        } else {
            (completion.selected + 1).min(completion.candidates.len().saturating_sub(1))
        };
    } else if editor_has_multiple_visual_rows(
        &app.input,
        app.cursor,
        LAST_WIDTH.load(std::sync::atomic::Ordering::Relaxed).max(1),
    ) {
        app.move_vertical(up);
    }
}

fn move_word_left(app: &mut App, delete: bool) {
    let cursor = app.cursor.min(app.input.len());
    let start = app.input[..cursor]
        .trim_end()
        .rmatch_indices(char::is_whitespace)
        .next()
        .map_or(0, |(index, separator)| index + separator.len());
    if delete {
        app.input.replace_range(start..cursor, "");
    }
    app.cursor = start;
    app.refresh_completion();
}

enum LineEdit {
    Home,
    End,
    DeleteToStart,
    DeleteToEnd,
}

fn edit_line(app: &mut App, edit: LineEdit) {
    let cursor = app.cursor.min(app.input.len());
    let target = if matches!(edit, LineEdit::Home | LineEdit::DeleteToStart) {
        app.input[..cursor].rfind('\n').map_or(0, |index| index + 1)
    } else {
        app.input[cursor..]
            .find('\n')
            .map_or(app.input.len(), |offset| cursor + offset)
    };
    if matches!(edit, LineEdit::DeleteToStart | LineEdit::DeleteToEnd) {
        app.input
            .replace_range(cursor.min(target)..cursor.max(target), "");
        app.cursor = cursor.min(target);
    } else {
        app.cursor = target;
    }
    app.refresh_completion();
}

pub(super) fn dismiss_temporary_state(app: &mut App) -> bool {
    if app.completion.take().is_some() {
        return true;
    }
    if app.resume_pick {
        app.resume_pick = false;
        app.pick_entries = None;
        return true;
    }
    if app.search.take().is_some() {
        return true;
    }
    app.highlighted.take().is_some()
}
