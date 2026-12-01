//! The Maliit virtual keyboard, the input method Aurora uses.
//!
//! Aurora's compositor has no `zwp_text_input_v3`, so the text-input-v3 path winit uses on the
//! desktop is dead there. Maliit instead exposes a D-Bus input context: the client calls
//! `showInputMethod` on `com.meego.inputmethod.uiserver1` and receives `commitString`, `keyEvent`
//! and `updateInputMethodArea` method calls on a private connection.
//!
//! The bridge is deliberately small and defensive: a missing Maliit (a desktop session, a locked
//! device) is a logged `Ime::Disabled`, never a panic, and no language is forced: the keyboard
//! follows the system layout, as the application's own locale does.
//!
//! Known limitation: `updateInputMethodArea` is read for logging only. It tells the client which
//! part of the surface the keyboard covers; winit has no event for that, and shrinking the window
//! behind the application's back would make the surface size disagree with the buffer egui draws.
//! The keyboard therefore overlays the window, and the caret position is not sent to Maliit (the
//! protocol's client-side `updateInputMethodArea` is not part of the Qt input-context interface).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::SyncConnection;
use dbus::channel::{Channel, Token};
use dbus::message::MatchRule;
use tracing::{debug, info, warn};

use crate::event::{ElementState, Ime, KeyEvent, WindowEvent};
use crate::keyboard::{Key, KeyCode, KeyLocation, NamedKey, NativeKeyCode, PhysicalKey};
use crate::platform_impl::linux::wayland::event_loop::sink::EventSink;
use crate::platform_impl::linux::wayland::{DeviceId, WindowId};
use crate::platform_impl::KeyEventExtra;

/// The session-bus name and object that publish Maliit's private address.
const ADDRESS_NAME: &str = "org.maliit.server";
const ADDRESS_PATH: &str = "/org/maliit/server/address";
const ADDRESS_INTERFACE: &str = "org.maliit.Server.Address";
const ADDRESS_PROPERTY: &str = "address";

/// The UI server that shows and hides the keyboard.
const SERVER_NAME: &str = "com.meego.inputmethod.uiserver1";
const SERVER_PATH: &str = "/com/meego/inputmethod/uiserver1";
const SERVER_INTERFACE: &str = "com.meego.inputmethod.uiserver1";

/// The input context on the private connection.
const CONTEXT_NAME: &str = "com.meego.inputmethod.inputcontext1";
const CONTEXT_PATH: &str = "/com/meego/inputmethod/inputcontext";

/// How long a D-Bus call may block. Maliit's own code waits five seconds; two is already a long
/// stall for a key press.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the worker waits for a message before checking whether it should stop.
const POLL_TIMEOUT: Duration = Duration::from_millis(30);

/// Qt's `QEvent::KeyPress` / `QEvent::KeyRelease`, the first argument of `keyEvent`.
const QT_KEY_PRESS: i32 = 6;

/// One event Maliit sent to the input context.
enum InputMethodEvent {
    /// Text committed by the keyboard.
    Text(String),
    /// Enter or Backspace, which Maliit sends as key events instead of text.
    Key { key: MaliitKey, pressed: bool },
    /// The rectangle the keyboard covers, in surface coordinates.
    Area { x: i32, y: i32, width: i32, height: i32 },
}

/// The keys Maliit's input context sends as `keyEvent`.
#[derive(Clone, Copy, Debug)]
enum MaliitKey {
    Enter,
    Backspace,
}

/// The keyboard bridge for one window.
pub(crate) struct MaliitInputMethod {
    /// The private connection Maliit calls back on, opened on the first `show`.
    ///
    /// Opening it during window creation stalled the first frame for seconds when the session
    /// bus had no Maliit (an SSH session, a desktop), so the window is never blocked on it.
    connection: Mutex<Option<Arc<SyncConnection>>>,
    /// Events received by the connection worker but not yet delivered to winit.
    events: Arc<Mutex<Vec<InputMethodEvent>>>,
    /// The match rule registered on the private connection, while the worker runs.
    token: Mutex<Option<Token>>,
    /// Whether the keyboard is asked to be shown and the worker should keep polling.
    running: Arc<AtomicBool>,
    /// The polling thread, while it runs.
    worker: Mutex<Option<JoinHandle<()>>>,
    /// The window the events belong to.
    window_id: WindowId,
    /// The sink the polling thread pushes window events into.
    events_sink: Arc<Mutex<EventSink>>,
    /// Wakes the event loop after the polling thread pushed an event.
    awakener: calloop::ping::Ping,
    /// Whether an `updateInputMethodArea` rectangle has been logged already.
    area_logged: AtomicBool,
}

impl MaliitInputMethod {
    /// Connect to Maliit's private bus. Does not show the keyboard.
    ///
    /// Fails when the session bus has no Maliit address (a desktop session without Maliit) or the
    /// private socket cannot be opened; the caller logs the reason and leaves IME disabled.
    pub(crate) fn new(
        window_id: WindowId,
        events_sink: Arc<Mutex<EventSink>>,
        awakener: calloop::ping::Ping,
    ) -> Self {
        Self {
            connection: Default::default(),
            events: Default::default(),
            token: Default::default(),
            running: Default::default(),
            worker: Default::default(),
            window_id,
            events_sink,
            awakener,
            area_logged: AtomicBool::new(false),
        }
    }

    /// Connect to Maliit's private bus, once.
    fn connection(&self) -> Result<Arc<SyncConnection>, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(slot) = self.connection.lock() {
            if let Some(connection) = slot.as_ref() {
                return Ok(connection.clone());
            }
        }

        let session = dbus::blocking::Connection::new_session()?;
        let address: String = {
            let proxy = session.with_proxy(ADDRESS_NAME, ADDRESS_PATH, CALL_TIMEOUT);
            proxy.get(ADDRESS_INTERFACE, ADDRESS_PROPERTY)?
        };
        debug!("Maliit publishes its private address at {address}");

        let channel = Channel::open_private(address.as_str())?;
        let connection = Arc::new(SyncConnection::from(channel));
        if let Ok(mut slot) = self.connection.lock() {
            *slot = Some(connection.clone());
        }
        Ok(connection)
    }

    /// Ask Maliit to show the keyboard and start delivering its events.
    pub(crate) fn show(&self) {
        if self.running.load(Ordering::Relaxed) {
            return;
        }

        let connection = match self.connection() {
            Ok(connection) => connection,
            Err(error) => {
                warn!("Maliit is not reachable, the on-screen keyboard stays off: {error}");
                return;
            },
        };

        if let Err(error) = self
            .ui_call(&connection, "activateContext")
            .and_then(|()| self.ui_call(&connection, "showInputMethod"))
        {
            warn!("Maliit did not show the keyboard: {error}");
            return;
        }

        match self.start_events(&connection) {
            Ok(token) => {
                if let Ok(mut slot) = self.token.lock() {
                    *slot = Some(token);
                }
            },
            Err(error) => {
                warn!("Maliit did not accept an input context: {error}");
                let _ = self.ui_call(&connection, "hideInputMethod");
                return;
            },
        }

        self.running.store(true, Ordering::Relaxed);
        let worker_connection = connection.clone();
        let events = self.events.clone();
        let events_sink = self.events_sink.clone();
        let awakener = self.awakener.clone();
        let running = self.running.clone();
        let window_id = self.window_id;
        let area_logged = self.area_logged.load(Ordering::Relaxed);

        let worker =
            std::thread::Builder::new().name("maliit-input-context".to_owned()).spawn(move || {
                let mut area_logged = area_logged;
                while running.load(Ordering::Relaxed) {
                    if let Err(error) = worker_connection.process(POLL_TIMEOUT) {
                        warn!("Maliit input context stopped: {error}");
                        break;
                    }

                    let received = match events.lock() {
                        Ok(mut slot) => std::mem::take(&mut *slot),
                        Err(_) => break,
                    };
                    if received.is_empty() {
                        continue;
                    }

                    if let Ok(mut sink) = events_sink.lock() {
                        for event in received {
                            push_event(&mut sink, window_id, event, &mut area_logged);
                        }
                    }
                    awakener.ping();
                }

                // The application must learn that the keyboard went away instead of keeping a
                // composition that no longer has an owner.
                if let Ok(mut sink) = events_sink.lock() {
                    sink.push_window_event(WindowEvent::Ime(Ime::Disabled), window_id);
                }
                awakener.ping();
            });

        match worker {
            Ok(handle) => {
                if let Ok(mut slot) = self.worker.lock() {
                    *slot = Some(handle);
                }
            },
            Err(error) => {
                warn!("Maliit events could not be watched: {error}");
                self.running.store(false, Ordering::Relaxed);
                self.stop_events(&connection);
                let _ = self.ui_call(&connection, "hideInputMethod");
            },
        }
    }

    /// Ask Maliit to hide the keyboard and stop the worker.
    pub(crate) fn hide(&self) {
        if !self.running.swap(false, Ordering::Relaxed) {
            return;
        }

        if let Ok(connection) = self.connection() {
            self.stop_events(&connection);
            if let Err(error) = self.ui_call(&connection, "hideInputMethod") {
                warn!("Maliit did not hide the keyboard: {error}");
            }
        }

        let handle = self.worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            // The worker wakes at least every `POLL_TIMEOUT` and exits on its own; joining only
            // orders the `Ime::Disabled` it pushes before a later `show`.
            let _ = handle.join();
        }
    }

    fn ui_call(&self, connection: &SyncConnection, member: &str) -> Result<(), dbus::Error> {
        let proxy = connection.with_proxy(SERVER_NAME, SERVER_PATH, CALL_TIMEOUT);
        proxy.method_call(SERVER_INTERFACE, member, ())
    }

    fn start_events(&self, connection: &SyncConnection) -> Result<Token, dbus::Error> {
        let events = self.events.clone();
        let proxy = connection.with_proxy(CONTEXT_NAME, CONTEXT_PATH, CALL_TIMEOUT);
        // The private connection is not a bus, so no `AddMatch` call is needed.
        proxy.match_start(
            MatchRule::new_method_call(),
            false,
            Box::new(move |message, _| {
                collect_event(&message, &events);
                true
            }),
        )
    }

    fn stop_events(&self, connection: &SyncConnection) {
        let token = self.token.lock().ok().and_then(|mut slot| slot.take());
        if let Some(token) = token {
            let proxy = connection.with_proxy(CONTEXT_NAME, CONTEXT_PATH, CALL_TIMEOUT);
            if let Err(error) = proxy.match_stop(token, false) {
                debug!("could not stop the Maliit match rule: {error}");
            }
        }
    }
}

impl Drop for MaliitInputMethod {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Ok(connection) = self.connection() {
            self.stop_events(&connection);
        }
        let handle = self.worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// Turn one D-Bus method call from Maliit into a queued event.
fn collect_event(message: &dbus::Message, events: &Mutex<Vec<InputMethodEvent>>) {
    let Some(member) = message.member() else { return };
    let event = match member.to_string().as_str() {
        "commitString" => {
            let (text, replacement_start, replacement_length, cursor) =
                message.get4::<String, i32, i32, i32>();
            let (Some(text), Some(replacement_start), Some(replacement_length), Some(cursor)) =
                (text, replacement_start, replacement_length, cursor)
            else {
                warn!("Maliit sent a commitString without its text");
                return;
            };
            debug!(
                "Maliit committed {text:?} (replace {replacement_length} at \
                 {replacement_start}, cursor {cursor})"
            );
            InputMethodEvent::Text(text)
        },
        "keyEvent" => {
            let (kind, _code, _modifiers, text) = message.get4::<i32, i32, i32, String>();
            let (Some(kind), Some(text)) = (kind, text) else {
                warn!("Maliit sent a keyEvent without its text");
                return;
            };
            let key = match text.as_str() {
                "\r" => MaliitKey::Enter,
                "\u{8}" => MaliitKey::Backspace,
                _ => {
                    debug!("Maliit sent an unknown key {text:?}, ignoring it");
                    return;
                },
            };
            InputMethodEvent::Key { key, pressed: kind == QT_KEY_PRESS }
        },
        "updateInputMethodArea" => {
            let (x, y, width, height) = message.get4::<i32, i32, i32, i32>();
            let (Some(x), Some(y), Some(width), Some(height)) = (x, y, width, height) else {
                warn!("Maliit sent an updateInputMethodArea without its rectangle");
                return;
            };
            InputMethodEvent::Area { x, y, width, height }
        },
        other => {
            debug!("Maliit sent an unhandled method {other}");
            return;
        },
    };

    if let Ok(mut slot) = events.lock() {
        slot.push(event);
    }
}

/// Push one Maliit event into the window's event sink.
fn push_event(
    sink: &mut EventSink,
    window_id: WindowId,
    event: InputMethodEvent,
    area_logged: &mut bool,
) {
    match event {
        InputMethodEvent::Text(text) => {
            if text.chars().count() == 1 {
                sink.push_window_event(keyboard_event(text_event(&text)), window_id);
            } else {
                sink.push_window_event(
                    WindowEvent::Ime(Ime::Preedit(text.clone(), Some((0, text.len())))),
                    window_id,
                );
                sink.push_window_event(WindowEvent::Ime(Ime::Commit(text)), window_id);
            }
        },
        InputMethodEvent::Key { key, pressed } => {
            sink.push_window_event(keyboard_event(key_event(key, pressed)), window_id);
        },
        InputMethodEvent::Area { x, y, width, height } => {
            if !*area_logged {
                *area_logged = true;
                info!(
                    "Maliit keyboard area: x {x}, y {y}, {width}x{height}. The keyboard overlays \
                     the window: winit has no event for a covered area and the surface keeps its \
                     size."
                );
            } else {
                debug!("Maliit keyboard area: x {x}, y {y}, {width}x{height}");
            }
        },
    }
}

fn keyboard_event(event: KeyEvent) -> WindowEvent {
    WindowEvent::KeyboardInput {
        device_id: crate::event::DeviceId(crate::platform_impl::DeviceId::Wayland(DeviceId)),
        event,
        is_synthetic: false,
    }
}

fn text_event(text: &str) -> KeyEvent {
    KeyEvent {
        physical_key: PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
        logical_key: Key::Character(text.into()),
        text: Some(text.into()),
        location: KeyLocation::Standard,
        state: ElementState::Pressed,
        repeat: false,
        platform_specific: KeyEventExtra {
            text_with_all_modifiers: None,
            key_without_modifiers: Key::Dead(None),
            latin_key: None,
            is_latin_layout: false,
        },
    }
}

fn key_event(key: MaliitKey, pressed: bool) -> KeyEvent {
    let (named, code) = match key {
        MaliitKey::Enter => (NamedKey::Enter, KeyCode::Enter),
        MaliitKey::Backspace => (NamedKey::Backspace, KeyCode::Backspace),
    };

    KeyEvent {
        physical_key: PhysicalKey::Code(code),
        logical_key: Key::Named(named),
        text: None,
        location: KeyLocation::Standard,
        state: if pressed { ElementState::Pressed } else { ElementState::Released },
        repeat: false,
        platform_specific: KeyEventExtra {
            text_with_all_modifiers: None,
            key_without_modifiers: Key::Dead(None),
            latin_key: None,
            is_latin_layout: false,
        },
    }
}
