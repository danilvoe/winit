//! The pure state machine behind the Maliit bridge.
//!
//! Maliit exposes an input context over a private D-Bus socket. The bridge has to turn the
//! application's IME intent (allowed, purpose, caret rectangle) into the server's context calls
//! and turn the server's callbacks into winit events. Keeping that translation free of D-Bus and
//! threads makes every transition testable on the host.

use crate::event::{ElementState, Ime, KeyEvent, WindowEvent};
use crate::keyboard::{Key, KeyCode, KeyLocation, NamedKey, NativeKeyCode, PhysicalKey};
use crate::platform_impl::KeyEventExtra;
use crate::window::ImePurpose;

/// A Maliit `(x, y, width, height)` rectangle in surface coordinates.
pub(super) type Area = (i32, i32, i32, i32);

/// The input state a focused text field publishes to Maliit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub purpose: ImePurpose,
    pub cursor: Option<Area>,
}

/// The fields of the `a{sv}` state map sent to `updateWidgetInformation`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WidgetInfo {
    pub focus: bool,
    pub cursor: Option<Area>,
    pub hidden_text: bool,
    pub prediction_enabled: bool,
    pub autocapitalization_enabled: bool,
    pub correction_enabled: bool,
    pub hints: i32,
}

impl WidgetInfo {
    /// The state of a focused field. Password fields never publish caret geometry and ask Maliit
    /// for hidden text; prediction and correction stay on only for ordinary prose.
    pub fn for_target(target: &Target) -> Self {
        let password = target.purpose == ImePurpose::Password;
        let interactive = target.purpose == ImePurpose::Normal;
        let hints = if password {
            0x1 | 0x2 | 0x4 | 0x40
        } else if target.purpose == ImePurpose::Terminal {
            0x4 | 0x40
        } else {
            0
        };
        Self {
            focus: true,
            cursor: if password { None } else { target.cursor },
            hidden_text: password,
            prediction_enabled: interactive,
            autocapitalization_enabled: interactive,
            correction_enabled: interactive,
            hints,
        }
    }

    /// The map sent when the window loses its input context.
    pub fn focus_lost() -> Self {
        Self {
            focus: false,
            cursor: None,
            hidden_text: false,
            prediction_enabled: false,
            autocapitalization_enabled: false,
            correction_enabled: false,
            hints: 0,
        }
    }
}

/// A call the bridge makes on `com.meego.inputmethod.uiserver1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ServerCall {
    Activate,
    Show,
    Hide,
    Reset,
    UpdateWidget { info: WidgetInfo, focus_changed: bool },
}

/// A method call Maliit made on the input context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum InputEvent {
    Sync { target: Option<Target>, reset: bool },
    Commit(String),
    Preedit { text: String, cursor: Option<(usize, usize)> },
    Key { key_type: i32, key: i32, text: String, auto_repeat: bool },
    Area { x: i32, y: i32, width: i32, height: i32 },
    Hide,
    ActivationLost,
    Disconnected,
}

/// What the bridge should do after one transition.
#[derive(Clone, Debug)]
pub(super) enum Effect {
    Window(WindowEvent),
    KeyboardArea(Option<Area>),
    Call(ServerCall),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    Hidden,
    Shown,
}

struct Active {
    target: Target,
    panel: Panel,
    keyboard_area: Option<Area>,
    preedit_visible: bool,
}

#[derive(Default)]
enum State {
    #[default]
    Inactive,
    Active(Active),
}

/// Maps IME intent and Maliit callbacks to server calls and window events.
#[derive(Default)]
pub(super) struct MaliitMachine {
    state: State,
}

impl MaliitMachine {
    #[cfg(test)]
    pub(super) fn is_active(&self) -> bool {
        matches!(self.state, State::Active(_))
    }

    pub(super) fn step(&mut self, event: InputEvent) -> Vec<Effect> {
        let mut out = Vec::new();
        match event {
            InputEvent::Sync { target, reset } => self.sync(target, reset, &mut out),
            InputEvent::Commit(text) => self.commit(&text, &mut out),
            InputEvent::Preedit { text, cursor } => self.preedit(text, cursor, &mut out),
            InputEvent::Key { key_type, key, text, auto_repeat } => {
                if matches!(self.state, State::Active(_)) {
                    if let Some(event) = qt_key_event(key_type, key, &text, auto_repeat) {
                        push_event(&mut out, keyboard_event(event));
                    }
                }
            },
            InputEvent::Area { x, y, width, height } => {
                if let State::Active(active) = &mut self.state {
                    if active.panel == Panel::Shown {
                        let area = (width > 0 && height > 0).then_some((x, y, width, height));
                        if active.keyboard_area != area {
                            active.keyboard_area = area;
                            out.push(Effect::KeyboardArea(area));
                        }
                    }
                }
            },
            InputEvent::Hide => {
                if let State::Active(active) = &mut self.state {
                    clear_preedit(active, &mut out);
                    if active.panel == Panel::Shown {
                        active.panel = Panel::Hidden;
                        push_event(&mut out, WindowEvent::Ime(Ime::Disabled));
                    }
                    clear_keyboard_area(active, &mut out);
                }
            },
            InputEvent::ActivationLost | InputEvent::Disconnected => {
                if let State::Active(mut active) = std::mem::take(&mut self.state) {
                    clear_preedit(&mut active, &mut out);
                    if active.panel == Panel::Shown {
                        push_event(&mut out, WindowEvent::Ime(Ime::Disabled));
                    }
                    clear_keyboard_area(&mut active, &mut out);
                }
            },
        }
        out
    }

    fn sync(&mut self, target: Option<Target>, reset: bool, out: &mut Vec<Effect>) {
        let Some(target) = target else {
            if let State::Active(mut active) = std::mem::take(&mut self.state) {
                clear_preedit(&mut active, out);
                if active.panel == Panel::Shown {
                    push_event(out, WindowEvent::Ime(Ime::Disabled));
                }
                clear_keyboard_area(&mut active, out);
                push_call(out, ServerCall::Hide);
                push_call(
                    out,
                    ServerCall::UpdateWidget {
                        info: WidgetInfo::focus_lost(),
                        focus_changed: true,
                    },
                );
            }
            return;
        };

        match &mut self.state {
            State::Active(active) => {
                let purpose_changed = active.target.purpose != target.purpose;
                let cursor_changed = active.target.cursor != target.cursor;
                active.target = target;
                if reset || purpose_changed {
                    clear_preedit(active, out);
                    push_call(out, ServerCall::Reset);
                    push_call(
                        out,
                        ServerCall::UpdateWidget {
                            info: WidgetInfo::for_target(&active.target),
                            focus_changed: true,
                        },
                    );
                    // A server-initiated hide stays in effect until an explicit reset or purpose
                    // change; updating the caret alone must not resurrect the panel.
                    if active.panel == Panel::Hidden {
                        push_call(out, ServerCall::Show);
                        push_event(out, WindowEvent::Ime(Ime::Enabled));
                        active.panel = Panel::Shown;
                    }
                } else if cursor_changed {
                    push_call(
                        out,
                        ServerCall::UpdateWidget {
                            info: WidgetInfo::for_target(&active.target),
                            focus_changed: false,
                        },
                    );
                }
            },
            State::Inactive => {
                let info = WidgetInfo::for_target(&target);
                self.state = State::Active(Active {
                    target,
                    panel: Panel::Shown,
                    keyboard_area: None,
                    preedit_visible: false,
                });
                push_call(out, ServerCall::Activate);
                push_call(out, ServerCall::UpdateWidget { info, focus_changed: true });
                push_call(out, ServerCall::Show);
                push_event(out, WindowEvent::Ime(Ime::Enabled));
            },
        }
    }

    fn commit(&mut self, text: &str, out: &mut Vec<Effect>) {
        let State::Active(active) = &mut self.state else { return };
        clear_preedit(active, out);
        if !text.is_empty() {
            push_event(out, WindowEvent::Ime(Ime::Preedit(String::new(), None)));
            push_event(out, WindowEvent::Ime(Ime::Commit(text.to_owned())));
        }
    }

    fn preedit(&mut self, text: String, cursor: Option<(usize, usize)>, out: &mut Vec<Effect>) {
        let State::Active(active) = &mut self.state else { return };
        active.preedit_visible = !text.is_empty();
        push_event(out, WindowEvent::Ime(Ime::Preedit(text, cursor)));
    }
}

fn clear_preedit(active: &mut Active, out: &mut Vec<Effect>) {
    if active.preedit_visible {
        active.preedit_visible = false;
        push_event(out, WindowEvent::Ime(Ime::Preedit(String::new(), None)));
    }
}

fn clear_keyboard_area(active: &mut Active, out: &mut Vec<Effect>) {
    if active.keyboard_area.take().is_some() {
        out.push(Effect::KeyboardArea(None));
    }
}

fn push_event(out: &mut Vec<Effect>, event: WindowEvent) {
    out.push(Effect::Window(event));
}

fn push_call(out: &mut Vec<Effect>, call: ServerCall) {
    out.push(Effect::Call(call));
}

fn keyboard_event(event: KeyEvent) -> WindowEvent {
    WindowEvent::KeyboardInput {
        device_id: crate::event::DeviceId(crate::platform_impl::DeviceId::Wayland(
            crate::platform_impl::linux::wayland::DeviceId,
        )),
        event,
        is_synthetic: false,
    }
}

/// Converts a Qt `keyEvent` callback into a winit key event.
///
/// Maliit sends `QEvent::KeyPress` (6) and `QEvent::KeyRelease` (7), the Qt key code, the text,
/// whether the key repeats and the request type. Request type 1 means the application does not
/// receive the key, so it is skipped.
pub(super) fn qt_key_event(
    key_type: i32,
    key: i32,
    text: &str,
    auto_repeat: bool,
) -> Option<KeyEvent> {
    let state = match key_type {
        6 => ElementState::Pressed,
        7 => ElementState::Released,
        _ => return None,
    };
    let (physical_key, logical_key) = if let Some((code, named)) = qt_named_key(key) {
        (PhysicalKey::Code(code), Key::Named(named))
    } else if !text.is_empty() {
        (PhysicalKey::Unidentified(NativeKeyCode::Unidentified), Key::Character(text.into()))
    } else {
        return None;
    };
    let text = (!text.is_empty()).then(|| text.into());
    Some(KeyEvent {
        physical_key,
        logical_key,
        text,
        location: KeyLocation::Standard,
        state,
        repeat: auto_repeat,
        platform_specific: KeyEventExtra {
            text_with_all_modifiers: None,
            key_without_modifiers: Key::Dead(None),
            latin_key: None,
            is_latin_layout: false,
        },
    })
}

fn qt_named_key(key: i32) -> Option<(KeyCode, NamedKey)> {
    Some(match key {
        0x01_000000 => (KeyCode::Escape, NamedKey::Escape),
        0x01_000001 | 0x01_000002 => (KeyCode::Tab, NamedKey::Tab),
        0x01_000003 => (KeyCode::Backspace, NamedKey::Backspace),
        0x01_000004 => (KeyCode::Enter, NamedKey::Enter),
        0x01_000005 => (KeyCode::NumpadEnter, NamedKey::Enter),
        0x01_000006 => (KeyCode::Insert, NamedKey::Insert),
        0x01_000007 => (KeyCode::Delete, NamedKey::Delete),
        0x01_000010 => (KeyCode::Home, NamedKey::Home),
        0x01_000011 => (KeyCode::End, NamedKey::End),
        0x01_000012 => (KeyCode::ArrowLeft, NamedKey::ArrowLeft),
        0x01_000013 => (KeyCode::ArrowUp, NamedKey::ArrowUp),
        0x01_000014 => (KeyCode::ArrowRight, NamedKey::ArrowRight),
        0x01_000015 => (KeyCode::ArrowDown, NamedKey::ArrowDown),
        0x01_000016 => (KeyCode::PageUp, NamedKey::PageUp),
        0x01_000017 => (KeyCode::PageDown, NamedKey::PageDown),
        0x20 => (KeyCode::Space, NamedKey::Space),
        _ => return None,
    })
}

/// Converts Maliit's UTF-16 cursor offset into a UTF-8 byte range for [`Ime::Preedit`].
pub(super) fn utf16_cursor_range(text: &str, cursor_pos: i32) -> Option<(usize, usize)> {
    if cursor_pos < 0 || text.is_empty() {
        return None;
    }
    let target = cursor_pos as usize;
    let mut units = 0usize;
    let mut byte = 0usize;
    for ch in text.chars() {
        let len = ch.len_utf16();
        if units + len > target {
            break;
        }
        units += len;
        byte += ch.len_utf8();
        if units == target {
            break;
        }
    }
    Some((byte, byte))
}

/// Converts a Maliit `updateInputMethodArea` rectangle to a logical keyboard inset from the
/// bottom edge of a full-screen window.
///
/// Aurora 5.2.2 reports a height-only `(0, 0, width, height)` rectangle anchored at the bottom;
/// earlier builds report a window-space rectangle whose `y` is the keyboard's top edge. An empty
/// rectangle means no keyboard.
pub(super) fn keyboard_inset_from_area(window_height_logical: u32, area: Option<Area>) -> f32 {
    let Some((_x, y, width, height)) = area else { return 0.0 };
    if width <= 0 || height <= 0 || window_height_logical == 0 {
        return 0.0;
    }
    let window_height = window_height_logical as f32;
    if y == 0 {
        return (height as f32).clamp(0.0, window_height);
    }
    if y < 0 || i64::from(y) >= i64::from(window_height_logical) {
        return 0.0;
    }
    (window_height - y as f32).clamp(0.0, window_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(cursor: Option<Area>) -> Target {
        Target { purpose: ImePurpose::Normal, cursor }
    }

    fn events(effects: &[Effect]) -> Vec<WindowEvent> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Window(event) => Some(event.clone()),
                _ => None,
            })
            .collect()
    }

    fn calls(effects: &[Effect]) -> Vec<ServerCall> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Call(call) => Some(call.clone()),
                _ => None,
            })
            .collect()
    }

    fn areas(effects: &[Effect]) -> Vec<Option<Area>> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::KeyboardArea(area) => Some(*area),
                _ => None,
            })
            .collect()
    }

    fn sync(machine: &mut MaliitMachine, target_value: Option<Target>) -> Vec<Effect> {
        machine.step(InputEvent::Sync { target: target_value, reset: false })
    }

    #[test]
    fn first_sync_activates_updates_shows_and_enables() {
        let mut machine = MaliitMachine::default();
        let effects = sync(&mut machine, Some(target(Some((10, 20, 2, 30)))));
        assert_eq!(
            calls(&effects),
            vec![
                ServerCall::Activate,
                ServerCall::UpdateWidget {
                    info: WidgetInfo::for_target(&target(Some((10, 20, 2, 30)))),
                    focus_changed: true,
                },
                ServerCall::Show,
            ]
        );
        assert_eq!(events(&effects), vec![WindowEvent::Ime(Ime::Enabled)]);
        assert!(matches!(machine.state, State::Active(_)));
    }

    #[test]
    fn cursor_only_update_does_not_show_a_server_hidden_panel() {
        let mut machine = MaliitMachine::default();
        sync(&mut machine, Some(target(None)));
        let hide = machine.step(InputEvent::Hide);
        assert_eq!(events(&hide), vec![WindowEvent::Ime(Ime::Disabled)]);

        let moved = sync(&mut machine, Some(target(Some((1, 2, 3, 4)))));
        assert_eq!(
            calls(&moved),
            vec![ServerCall::UpdateWidget {
                info: WidgetInfo::for_target(&target(Some((1, 2, 3, 4)))),
                focus_changed: false,
            }]
        );
        assert!(events(&moved).is_empty(), "a caret move must not reopen the keyboard");

        let reset = machine
            .step(InputEvent::Sync { target: Some(target(Some((1, 2, 3, 4)))), reset: true });
        assert!(matches!(
            calls(&reset).as_slice(),
            [
                ServerCall::Reset,
                ServerCall::UpdateWidget { focus_changed: true, .. },
                ServerCall::Show
            ]
        ));
        assert_eq!(events(&reset), vec![WindowEvent::Ime(Ime::Enabled)]);
    }

    #[test]
    fn password_fields_hide_text_and_never_publish_a_caret() {
        let info = WidgetInfo::for_target(&Target {
            purpose: ImePurpose::Password,
            cursor: Some((1, 2, 3, 4)),
        });
        assert!(info.hidden_text);
        assert_eq!(info.cursor, None);
        assert!(!info.prediction_enabled);
        assert!(!info.correction_enabled);
        assert_ne!(info.hints, 0);
    }

    #[test]
    fn terminal_fields_disable_prediction_but_keep_the_caret() {
        let info = WidgetInfo::for_target(&Target {
            purpose: ImePurpose::Terminal,
            cursor: Some((1, 2, 3, 4)),
        });
        assert_eq!(info.cursor, Some((1, 2, 3, 4)));
        assert!(!info.hidden_text);
        assert!(!info.prediction_enabled);
        assert_ne!(info.hints, 0);
    }

    #[test]
    fn disabling_clears_preedit_area_and_hides_the_panel() {
        let mut machine = MaliitMachine::default();
        sync(&mut machine, Some(target(None)));
        machine.step(InputEvent::Preedit { text: "ab".into(), cursor: Some((0, 2)) });
        machine.step(InputEvent::Area { x: 0, y: 1000, width: 720, height: 600 });

        let effects = sync(&mut machine, None);
        assert_eq!(
            events(&effects),
            vec![
                WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                WindowEvent::Ime(Ime::Disabled),
            ]
        );
        assert_eq!(areas(&effects), vec![None]);
        assert_eq!(
            calls(&effects),
            vec![
                ServerCall::Hide,
                ServerCall::UpdateWidget { info: WidgetInfo::focus_lost(), focus_changed: true },
            ]
        );
        assert!(!machine.is_active());
    }

    #[test]
    fn commit_clears_composition_before_the_commit_event() {
        let mut machine = MaliitMachine::default();
        sync(&mut machine, Some(target(None)));
        machine.step(InputEvent::Preedit { text: "при".into(), cursor: Some((0, 6)) });
        let effects = machine.step(InputEvent::Commit("привет".into()));
        assert_eq!(
            events(&effects),
            vec![
                WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                WindowEvent::Ime(Ime::Commit("привет".into())),
            ]
        );
    }

    #[test]
    fn empty_commit_only_clears_composition() {
        let mut machine = MaliitMachine::default();
        sync(&mut machine, Some(target(None)));
        machine.step(InputEvent::Preedit { text: "x".into(), cursor: Some((0, 1)) });
        let effects = machine.step(InputEvent::Commit(String::new()));
        let event = events(&effects);
        assert!(event.iter().all(
            |event| matches!(event, WindowEvent::Ime(Ime::Preedit(text, None)) if text.is_empty())
        ));
        assert!(!event.iter().any(|event| matches!(event, WindowEvent::Ime(Ime::Commit(_)))));
    }

    #[test]
    fn keyboard_area_tracks_window_space_and_height_only_rectangles() {
        let mut machine = MaliitMachine::default();
        sync(&mut machine, Some(target(None)));
        let first = machine.step(InputEvent::Area { x: 0, y: 1000, width: 720, height: 600 });
        assert_eq!(areas(&first), vec![Some((0, 1000, 720, 600))]);
        let same = machine.step(InputEvent::Area { x: 0, y: 1000, width: 720, height: 600 });
        assert!(areas(&same).is_empty(), "an unchanged area must not repaint");
        let empty = machine.step(InputEvent::Area { x: 0, y: 0, width: 0, height: 0 });
        assert_eq!(areas(&empty), vec![None]);
    }

    #[test]
    fn hide_and_disconnect_emit_disabled_only_once() {
        let mut machine = MaliitMachine::default();
        sync(&mut machine, Some(target(None)));
        let hide = machine.step(InputEvent::Hide);
        assert_eq!(events(&hide), vec![WindowEvent::Ime(Ime::Disabled)]);
        let lost = machine.step(InputEvent::ActivationLost);
        assert!(events(&lost).is_empty());
        assert!(!machine.is_active());
    }

    #[test]
    fn qt_key_events_cover_backspace_enter_and_text() {
        let backspace = qt_key_event(6, 0x01_000003, "", false).unwrap();
        assert_eq!(backspace.logical_key, Key::Named(NamedKey::Backspace));
        assert_eq!(backspace.state, ElementState::Pressed);
        assert!(!backspace.text.is_some());

        let enter = qt_key_event(7, 0x01_000004, "\r", true).unwrap();
        assert_eq!(enter.logical_key, Key::Named(NamedKey::Enter));
        assert_eq!(enter.state, ElementState::Released);
        assert!(enter.repeat);

        let letter = qt_key_event(6, 0, "я", false).unwrap();
        assert_eq!(letter.logical_key, Key::Character("я".into()));
        assert_eq!(letter.text.as_deref(), Some("я"));

        assert!(qt_key_event(5, 0, "x", false).is_none());
        assert!(qt_key_event(6, 0, "", false).is_none());
    }

    #[test]
    fn utf16_cursor_maps_surrogate_pairs_to_utf8_boundaries() {
        assert_eq!(utf16_cursor_range("", 0), None);
        assert_eq!(utf16_cursor_range("ab", -1), None);
        assert_eq!(utf16_cursor_range("ab", 0), Some((0, 0)));
        assert_eq!(utf16_cursor_range("ab", 1), Some((1, 1)));
        assert_eq!(utf16_cursor_range("😀x", 2), Some((4, 4)));
        assert_eq!(utf16_cursor_range("😀x", 3), Some((5, 5)));
        assert_eq!(utf16_cursor_range("ab", 99), Some((2, 2)));
    }

    #[test]
    fn keyboard_inset_handles_top_edge_and_height_only_areas() {
        assert_eq!(keyboard_inset_from_area(1600, None), 0.0);
        assert_eq!(keyboard_inset_from_area(1600, Some((0, 1000, 720, 600))), 600.0);
        assert_eq!(keyboard_inset_from_area(1600, Some((0, 0, 720, 536))), 536.0);
        assert_eq!(keyboard_inset_from_area(1600, Some((0, 0, 720, 2000))), 1600.0);
        assert_eq!(keyboard_inset_from_area(1600, Some((0, 1500, 720, 500))), 100.0);
        assert_eq!(keyboard_inset_from_area(1600, Some((0, 1600, 720, 600))), 0.0);
        assert_eq!(keyboard_inset_from_area(1600, Some((0, -1, 720, 600))), 0.0);
        assert_eq!(keyboard_inset_from_area(1600, Some((0, 0, 0, 0))), 0.0);
        assert_eq!(keyboard_inset_from_area(0, Some((0, 0, 720, 600))), 0.0);
    }
}
