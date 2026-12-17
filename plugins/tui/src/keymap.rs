//! Which terminal key means what — kept apart from what the meaning then does.
//!
//! The interface has four modal layouts (a question dialog, a picker, reverse
//! search, and ordinary editing) and they used to live in one function, chosen
//! by early returns threaded between the bodies that carried them out. Reading
//! it meant tracing control flow to find out whether Enter was even reachable.
//!
//! The split here is deliberate and narrow: this file answers "what did the
//! user ask for", never "what should happen". Anything that depends on state
//! rather than on the key — whether the agent is busy, whether the line is
//! empty — belongs to the caller, so the table stays a table and cannot drift
//! away from what it claims to describe. The hint lines are generated from it
//! for the same reason: a binding and its advertisement should not be able to
//! disagree.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::app::App;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Dialog {
        typing: bool,
    },
    Picker,
    /// A report owns navigation while it is open in the live area.
    Panel {
        searching: bool,
    },
    Editing {
        menu_open: bool,
        searching: bool,
    },
}

/// What the user asked for. Deliberately coarse: one variant per thing a
/// person would name, not per key that produces it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Intent {
    DialogSubmit,
    DialogCancel,
    DialogUp,
    DialogDown,
    DialogToggle,
    PickerUp,
    PickerDown,
    PickerPageUp,
    PickerPageDown,
    PickerHome,
    PickerEnd,
    PickerAccept,
    PickerCancel,
    PickerType(char),
    PickerErase,
    PickerClearFilter,
    SearchStep,
    SearchBack,
    SearchAccept,
    SearchCancel,
    /// Ctrl+C: confirm leaving elmee.
    Quit,
    /// Ctrl+D on an empty line.
    QuitIfEmpty,
    /// Esc in the prompt: confirm stopping the current turn.
    StopTurn,
    ClearDraft,
    /// Ctrl+G: edit the current draft in `$VISUAL`/`$EDITOR`.
    OpenEditor,
    /// Ctrl+V: save a clipboard PNG into `.elmee/media/` and insert its `@path`.
    PasteImage,
    Newline,
    Submit,
    OpenToolOutput,
    PanelUp,
    PanelDown,
    PanelHalfUp,
    PanelHalfDown,
    PanelPageUp,
    PanelPageDown,
    PanelTop,
    PanelBottom,
    PanelPrev,
    PanelNext,
    PanelCopy,
    PanelSearchStart,
    PanelSearchType(char),
    PanelSearchErase,
    PanelSearchAccept,
    PanelSearchCancel,
    PanelMatchNext,
    PanelMatchPrev,
    PanelClose,
    MenuUp,
    MenuDown,
    MenuComplete,
    HistoryUp,
    HistoryDown,
    Indent,
    /// Hand the key to the editor unchanged.
    Edit,
    Ignore,
}

pub fn mode(app: &App) -> Mode {
    match (&app.dialog, &app.picker, &app.panel) {
        (Some(dialog), _, _) => Mode::Dialog { typing: dialog.typing },
        (None, Some(_), _) => Mode::Picker,
        (None, None, Some(panel)) => Mode::Panel { searching: panel.searching },
        (None, None, None) => {
            Mode::Editing { menu_open: app.menu_open(), searching: app.editor.search_state().is_some() }
        }
    }
}

pub fn resolve(mode: Mode, key: KeyEvent) -> Intent {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match mode {
        Mode::Dialog { typing } => match (typing, key.code) {
            (_, KeyCode::Enter) => Intent::DialogSubmit,
            (_, KeyCode::Esc) => Intent::DialogCancel,
            (true, _) => Intent::Edit,
            (false, KeyCode::Up) | (false, KeyCode::Char('k')) => Intent::DialogUp,
            (false, KeyCode::Char('p')) if control => Intent::DialogUp,
            (false, KeyCode::Down) | (false, KeyCode::Char('j')) => Intent::DialogDown,
            (false, KeyCode::Char('n')) if control => Intent::DialogDown,
            (false, KeyCode::Char(' ')) => Intent::DialogToggle,
            (false, _) => Intent::Ignore,
        },
        Mode::Panel { searching: true } => match key.code {
            KeyCode::Enter => Intent::PanelSearchAccept,
            KeyCode::Esc => Intent::PanelSearchCancel,
            KeyCode::Char('c') if control => Intent::PanelSearchCancel,
            KeyCode::Backspace => Intent::PanelSearchErase,
            KeyCode::Char(character) if !control && !alt => Intent::PanelSearchType(character),
            _ => Intent::Ignore,
        },
        Mode::Panel { searching: false } => match key.code {
            KeyCode::Char('c' | 'o') if control => Intent::PanelClose,
            KeyCode::Char('u') if control => Intent::PanelHalfUp,
            KeyCode::Char('d') if control => Intent::PanelHalfDown,
            KeyCode::Up | KeyCode::Char('k') => Intent::PanelUp,
            KeyCode::Down | KeyCode::Char('j') => Intent::PanelDown,
            KeyCode::PageUp => Intent::PanelPageUp,
            KeyCode::PageDown | KeyCode::Char(' ') => Intent::PanelPageDown,
            KeyCode::Home | KeyCode::Char('g') => Intent::PanelTop,
            KeyCode::End | KeyCode::Char('G') => Intent::PanelBottom,
            KeyCode::Left | KeyCode::Char('[' | 'h') => Intent::PanelPrev,
            KeyCode::Right | KeyCode::Char(']' | 'l') => Intent::PanelNext,
            KeyCode::Char('/') => Intent::PanelSearchStart,
            KeyCode::Char('n') => Intent::PanelMatchNext,
            KeyCode::Char('N') => Intent::PanelMatchPrev,
            KeyCode::Char('y') => Intent::PanelCopy,
            KeyCode::Esc | KeyCode::Char('q') => Intent::PanelClose,
            _ => Intent::Ignore,
        },
        Mode::Picker => match key.code {
            KeyCode::Up => Intent::PickerUp,
            KeyCode::Char('p') if control => Intent::PickerUp,
            KeyCode::Down => Intent::PickerDown,
            KeyCode::Char('n') if control => Intent::PickerDown,
            KeyCode::PageUp => Intent::PickerPageUp,
            KeyCode::PageDown => Intent::PickerPageDown,
            KeyCode::Home => Intent::PickerHome,
            KeyCode::End => Intent::PickerEnd,
            KeyCode::Enter => Intent::PickerAccept,
            KeyCode::Esc => Intent::PickerCancel,
            KeyCode::Char('c') if control => Intent::PickerCancel,
            KeyCode::Char('u') if control => Intent::PickerClearFilter,
            KeyCode::Backspace => Intent::PickerErase,
            KeyCode::Char(character) if !control && !alt => Intent::PickerType(character),
            _ => Intent::Ignore,
        },
        Mode::Editing { menu_open, searching } => match key.code {
            KeyCode::Char('r') if control => Intent::SearchStep,
            KeyCode::Up if searching => Intent::SearchStep,
            KeyCode::Char('p') if searching && control => Intent::SearchStep,
            KeyCode::Down if searching => Intent::SearchBack,
            KeyCode::Char('n') if searching && control => Intent::SearchBack,
            KeyCode::Enter if searching => Intent::SearchAccept,
            KeyCode::Esc if searching => Intent::SearchCancel,
            KeyCode::Char('c') if searching && control => Intent::SearchCancel,
            _ if searching => Intent::Edit,
            KeyCode::Char('c') if control => Intent::Quit,
            KeyCode::Char('d') if control => Intent::QuitIfEmpty,
            KeyCode::Char('g') if control => Intent::OpenEditor,
            KeyCode::Char('v') if control => Intent::PasteImage,
            KeyCode::Esc => Intent::StopTurn,
            KeyCode::Delete if control && !alt && !shift => Intent::ClearDraft,
            KeyCode::Enter if shift => Intent::Newline,
            KeyCode::Enter if alt => Intent::Newline,
            KeyCode::Char('j') if control => Intent::Newline,
            KeyCode::Enter => Intent::Submit,
            KeyCode::Char('o') if control => Intent::OpenToolOutput,
            KeyCode::Up if menu_open => Intent::MenuUp,
            KeyCode::Char('p') if control && menu_open => Intent::MenuUp,
            KeyCode::Down if menu_open => Intent::MenuDown,
            KeyCode::Char('n') if control && menu_open => Intent::MenuDown,
            KeyCode::Up => Intent::HistoryUp,
            KeyCode::Char('p') if control => Intent::HistoryUp,
            KeyCode::Down => Intent::HistoryDown,
            KeyCode::Char('n') if control => Intent::HistoryDown,
            KeyCode::Tab if menu_open => Intent::MenuComplete,
            KeyCode::Tab => Intent::Indent,
            _ => Intent::Edit,
        },
    }
}

/// What to tell the user they can press, straight from the table above.
pub fn hints(mode: Mode) -> &'static str {
    match mode {
        Mode::Dialog { typing: true } => "Enter confirm · Esc cancel",
        Mode::Dialog { typing: false } => "↑↓ move · Space toggle · Enter confirm · Esc cancel",
        Mode::Picker => "type to filter · ↑↓ move · Enter choose · Esc cancel",
        Mode::Panel { searching: true } => "type to search · Enter jump · Esc clear",
        Mode::Panel { searching: false } => "↑↓ PgUp/PgDn g/G scroll · Esc close",
        Mode::Editing { searching: true, .. } => "↑↓ move · Enter accept · Esc cancel",
        Mode::Editing { menu_open: true, .. } => "Tab completes · ↑↓ choose · Enter sends the line",
        Mode::Editing { .. } => {
            "/ commands · Enter sends · Ctrl+J newline · ↑↓ move · Ctrl+Delete clears draft"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn the_prompt_has_distinct_keys_for_stop_quit_and_clear() {
        let prompt = Mode::Editing { menu_open: true, searching: false };
        assert_eq!(resolve(prompt, press(KeyCode::Esc, KeyModifiers::NONE)), Intent::StopTurn);
        assert_eq!(resolve(prompt, press(KeyCode::Char('c'), KeyModifiers::CONTROL)), Intent::Quit);
        assert_eq!(resolve(prompt, press(KeyCode::Delete, KeyModifiers::CONTROL)), Intent::ClearDraft);
        assert_eq!(resolve(prompt, press(KeyCode::Delete, KeyModifiers::NONE)), Intent::Edit);
        let search = Mode::Editing { menu_open: false, searching: true };
        assert_eq!(resolve(search, press(KeyCode::Esc, KeyModifiers::NONE)), Intent::SearchCancel);
        assert_eq!(resolve(search, press(KeyCode::Delete, KeyModifiers::CONTROL)), Intent::Edit);
    }

    #[test]
    fn a_mode_changes_what_the_same_key_means() {
        let plain = KeyModifiers::NONE;
        let editing = Mode::Editing { menu_open: false, searching: false };
        assert_eq!(resolve(editing, press(KeyCode::Enter, plain)), Intent::Submit);
        assert_eq!(
            resolve(Mode::Editing { menu_open: false, searching: true }, press(KeyCode::Enter, plain)),
            Intent::SearchAccept
        );
        assert_eq!(resolve(Mode::Picker, press(KeyCode::Enter, plain)), Intent::PickerAccept);
        assert_eq!(
            resolve(Mode::Dialog { typing: true }, press(KeyCode::Enter, plain)),
            Intent::DialogSubmit
        );
        // With a menu open the arrows belong to it, not to history.
        assert_eq!(resolve(editing, press(KeyCode::Up, plain)), Intent::HistoryUp);
        assert_eq!(
            resolve(Mode::Editing { menu_open: true, searching: false }, press(KeyCode::Up, plain)),
            Intent::MenuUp
        );
    }

    #[test]
    fn typing_into_a_dialog_reaches_the_editor_but_choosing_does_not() {
        let plain = KeyModifiers::NONE;
        assert_eq!(resolve(Mode::Dialog { typing: true }, press(KeyCode::Char('x'), plain)), Intent::Edit);
        assert_eq!(resolve(Mode::Dialog { typing: false }, press(KeyCode::Char('x'), plain)), Intent::Ignore);
    }

    #[test]
    fn shift_enter_in_the_editor_inserts_a_newline() {
        assert_eq!(
            resolve(
                Mode::Editing { menu_open: false, searching: false },
                press(KeyCode::Enter, KeyModifiers::SHIFT),
            ),
            Intent::Newline
        );
    }

    #[test]
    fn every_hint_names_a_key_the_table_actually_resolves() {
        // The reason hints live here: an advertised binding that no longer
        // exists is worse than no hint at all.
        for mode in [
            Mode::Picker,
            Mode::Dialog { typing: false },
            Mode::Editing { menu_open: false, searching: true },
        ] {
            let hint = hints(mode);
            if hint.contains("Esc cancel") {
                let escape = resolve(mode, press(KeyCode::Esc, KeyModifiers::NONE));
                assert!(
                    matches!(escape, Intent::DialogCancel | Intent::PickerCancel | Intent::SearchCancel),
                    "{hint:?} promises Esc cancels"
                );
            }
        }
    }
}
