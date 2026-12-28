//! The Maliit virtual keyboard, the input method Aurora uses.
//!
//! Aurora's compositor has no `zwp_text_input_v3`, so the text-input-v3 path winit uses on the
//! desktop is dead there. Maliit instead exposes a D-Bus input context: the client calls
//! `activateContext`, `updateWidgetInformation`, `showInputMethod` and `hideInputMethod` on
//! `com.meego.inputmethod.uiserver1`, and Maliit calls `commitString`, `updatePreedit`, `keyEvent`,
//! `updateInputMethodArea` and `imInitiatedHide` on the client's private connection.
//!
//! The bridge is deliberately defensive: a missing Maliit (a desktop session, a locked device) is
//! a logged warning, never a panic, and no language is forced: the keyboard follows the system
//! layout, as the application's own locale does. The connection and all D-Bus calls run on one
//! lazy worker thread, so the event loop never blocks on Maliit and a session without Maliit does
//! not delay the first frame.

mod machine;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::{Connection, SyncConnection};
use dbus::channel::Channel;
use dbus::message::MatchRule;
use tracing::{debug, warn};

use crate::event::WindowEvent;
use crate::platform_impl::linux::wayland::event_loop::sink::EventSink;
use crate::platform_impl::linux::wayland::WindowId;
use crate::window::ImePurpose;

use machine::{
    keyboard_inset_from_area, utf16_cursor_range, Area, Effect, InputEvent, MaliitMachine,
    ServerCall, Target, WidgetInfo,
};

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

/// How long the worker waits for a message before checking its command channel.
const POLL_TIMEOUT: Duration = Duration::from_millis(20);

/// How long to wait before retrying a failed connection while a field still wants the keyboard.
const RECONNECT_DELAY: Duration = Duration::from_millis(500);

struct Shared {
    window_id: WindowId,
    events_sink: Arc<Mutex<EventSink>>,
    awakener: calloop::ping::Ping,
    keyboard_area: Mutex<Option<Area>>,
}

impl Shared {
    fn push_event(&self, event: WindowEvent) {
        if let Ok(mut sink) = self.events_sink.lock() {
            sink.push_window_event(event, self.window_id);
        }
        self.awakener.ping();
    }

    fn set_keyboard_area(&self, area: Option<Area>) -> bool {
        let changed = match self.keyboard_area.lock() {
            Ok(mut slot) => {
                if *slot == area {
                    false
                } else {
                    *slot = area;
                    true
                }
            },
            Err(_) => false,
        };
        if changed {
            self.push_event(WindowEvent::RedrawRequested);
        }
        changed
    }
}

/// The keyboard bridge for one window.
pub(crate) struct MaliitInputMethod {
    shared: Arc<Shared>,
    desired: Mutex<Desired>,
    commands: Mutex<Option<Sender<Command>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

struct Desired {
    allowed: bool,
    purpose: ImePurpose,
    cursor: Option<Area>,
    reset: bool,
}

impl Desired {
    fn target(&self) -> Option<Target> {
        self.allowed.then_some(Target { purpose: self.purpose, cursor: self.cursor })
    }
}

enum Command {
    Sync { target: Option<Target>, reset: bool },
    Stop,
}

impl MaliitInputMethod {
    /// Create a bridge without connecting or spawning a thread. Does not show the keyboard.
    pub(crate) fn new(
        window_id: WindowId,
        events_sink: Arc<Mutex<EventSink>>,
        awakener: calloop::ping::Ping,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                window_id,
                events_sink,
                awakener,
                keyboard_area: Mutex::new(None),
            }),
            desired: Mutex::new(Desired {
                allowed: false,
                purpose: ImePurpose::Normal,
                cursor: None,
                reset: false,
            }),
            commands: Mutex::new(None),
            worker: Mutex::new(None),
        }
    }

    /// Ask Maliit to show the keyboard and start delivering its events.
    pub(crate) fn show(&self) {
        self.update(|desired| desired.allowed = true);
    }

    /// Ask Maliit to hide the keyboard and stop delivering its events.
    pub(crate) fn hide(&self) {
        self.update(|desired| desired.allowed = false);
    }

    /// Publish the caret rectangle used by `updateWidgetInformation`.
    pub(crate) fn set_cursor(&self, cursor: Option<Area>) {
        self.update(|desired| desired.cursor = cursor);
    }

    /// Change the input purpose (normal, password or terminal).
    pub(crate) fn set_purpose(&self, purpose: ImePurpose) {
        self.update(|desired| desired.purpose = purpose);
    }

    /// Reset the active input context (for example after a programmatic field change).
    pub(crate) fn reset(&self) {
        self.update(|desired| {
            if desired.allowed {
                desired.reset = true;
            }
        });
    }

    /// The keyboard's covered area in surface coordinates, as last reported by Maliit.
    pub(crate) fn keyboard_area(&self) -> Option<Area> {
        self.shared.keyboard_area.lock().ok().and_then(|area| *area)
    }

    /// The keyboard's inset from the bottom of a window of `window_height_logical` logical units.
    pub(crate) fn keyboard_inset(&self, window_height_logical: u32) -> f32 {
        keyboard_inset_from_area(window_height_logical, self.keyboard_area())
    }

    fn update(&self, change: impl FnOnce(&mut Desired)) {
        let mut desired = self.desired.lock().unwrap_or_else(|error| error.into_inner());
        change(&mut desired);
        let target = desired.target();
        let reset = std::mem::take(&mut desired.reset);
        drop(desired);

        if target.is_some() {
            self.ensure_worker();
        }
        let sender = self.commands.lock().ok().and_then(|slot| slot.clone());
        if let Some(sender) = sender {
            let _ = sender.send(Command::Sync { target, reset });
        }
    }

    fn ensure_worker(&self) {
        if self.commands.lock().map_or(true, |slot| slot.is_some()) {
            return;
        }

        let (sender, receiver) = mpsc::channel();
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new()
            .name("winit-maliit-ime".to_owned())
            .spawn(move || run_worker(receiver, shared));

        match spawned {
            Ok(handle) => {
                if let Ok(mut slot) = self.commands.lock() {
                    *slot = Some(sender);
                }
                if let Ok(mut slot) = self.worker.lock() {
                    *slot = Some(handle);
                }
            },
            Err(error) => warn!("Maliit worker could not start: {error}"),
        }
    }
}

impl Drop for MaliitInputMethod {
    fn drop(&mut self) {
        let sender = self.commands.lock().ok().and_then(|mut slot| slot.take());
        if let Some(sender) = sender {
            let _ = sender.send(Command::Stop);
        }
        let handle = self.worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        if let Ok(mut area) = self.shared.keyboard_area.lock() {
            *area = None;
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    machine: MaliitMachine,
    incoming: Arc<Mutex<VecDeque<InputEvent>>>,
    connection: Option<SyncConnection>,
    desired: Option<Target>,
    desired_reset: bool,
    retry_at: Option<Instant>,
    failure_logged: bool,
}

fn run_worker(commands: Receiver<Command>, shared: Arc<Shared>) {
    let mut worker = Worker {
        shared,
        machine: MaliitMachine::default(),
        incoming: Default::default(),
        connection: None,
        desired: None,
        desired_reset: false,
        retry_at: None,
        failure_logged: false,
    };

    loop {
        let mut stop = false;
        loop {
            match commands.try_recv() {
                Ok(Command::Sync { target, reset }) => {
                    if target.is_some() {
                        worker.desired_reset |= reset;
                    } else {
                        worker.desired_reset = false;
                    }
                    worker.desired = target;
                    worker.apply_desired();
                },
                Ok(Command::Stop) => {
                    stop = true;
                    break;
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    stop = true;
                    break;
                },
            }
        }
        if stop {
            worker.shutdown();
            break;
        }

        worker.maybe_connect();
        if let Some(connection) = worker.connection.as_ref() {
            if let Err(error) = connection.process(POLL_TIMEOUT) {
                debug!("Maliit connection stopped: {error}");
                worker.drop_connection();
            } else {
                worker.drain_incoming();
            }
        } else {
            worker.drain_incoming();
            std::thread::sleep(POLL_TIMEOUT);
        }
    }
}

impl Worker {
    fn maybe_connect(&mut self) {
        if self.connection.is_some() || self.desired.is_none() {
            return;
        }
        if self.retry_at.is_some_and(|at| at > Instant::now()) {
            return;
        }

        match connect_maliit() {
            Ok(connection) => {
                let proxy = connection.with_proxy(CONTEXT_NAME, CONTEXT_PATH, CALL_TIMEOUT);
                let incoming = self.incoming.clone();
                match proxy.match_start(
                    MatchRule::new_method_call(),
                    false,
                    Box::new(move |message, _| {
                        collect_event(&message, &incoming);
                        true
                    }),
                ) {
                    Ok(_token) => {
                        self.connection = Some(connection);
                        self.retry_at = None;
                        self.failure_logged = false;
                        self.apply_desired();
                    },
                    Err(error) => {
                        self.note_failure(format_args!(
                            "Maliit did not accept an input context: {error}"
                        ));
                        self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
                    },
                }
            },
            Err(error) => {
                self.note_failure(format_args!(
                    "Maliit is not reachable, the on-screen keyboard stays off: {error}"
                ));
                self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
            },
        }
    }

    fn note_failure(&mut self, message: std::fmt::Arguments<'_>) {
        if self.failure_logged {
            debug!("{message}; will retry");
        } else {
            self.failure_logged = true;
            warn!("{message}; will retry while a text field is focused");
        }
    }

    fn apply_desired(&mut self) {
        if self.connection.is_none() {
            return;
        }
        let reset = std::mem::take(&mut self.desired_reset);
        let effects = self.machine.step(InputEvent::Sync { target: self.desired.clone(), reset });
        self.apply_effects(effects);
    }

    fn drain_incoming(&mut self) {
        loop {
            let event = match self.incoming.lock() {
                Ok(mut queue) => queue.pop_front(),
                Err(_) => None,
            };
            let Some(event) = event else { break };
            let effects = self.machine.step(event);
            self.apply_effects(effects);
            if self.connection.is_none() {
                break;
            }
        }
    }

    fn apply_effects(&mut self, effects: Vec<Effect>) {
        let mut call_failed = false;
        for effect in effects {
            match effect {
                Effect::Window(event) => self.shared.push_event(event),
                Effect::KeyboardArea(area) => {
                    self.shared.set_keyboard_area(area);
                },
                Effect::Call(call) => {
                    if call_failed {
                        continue;
                    }
                    let Some(connection) = self.connection.as_ref() else { continue };
                    if let Err(error) = execute_call(connection, &call) {
                        debug!("Maliit call failed: {error}");
                        call_failed = true;
                    }
                },
            }
        }
        if call_failed {
            self.drop_connection();
        }
    }

    fn drop_connection(&mut self) {
        if self.connection.take().is_none() {
            return;
        }
        if let Ok(mut queue) = self.incoming.lock() {
            queue.clear();
        }
        let effects = self.machine.step(InputEvent::Disconnected);
        self.apply_effects(effects);
        self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
    }

    fn shutdown(&mut self) {
        if self.connection.is_some() {
            let effects = self.machine.step(InputEvent::Sync { target: None, reset: false });
            self.apply_effects(effects);
        }
        if let Ok(mut queue) = self.incoming.lock() {
            queue.clear();
        }
        self.connection = None;
    }
}

fn connect_maliit() -> Result<SyncConnection, String> {
    if let Ok(session) = Connection::new_session() {
        let proxy = session.with_proxy(ADDRESS_NAME, ADDRESS_PATH, CALL_TIMEOUT);
        if let Ok(address) = proxy.get::<String>(ADDRESS_INTERFACE, ADDRESS_PROPERTY) {
            if let Ok(channel) = Channel::open_private(address.as_str()) {
                return Ok(SyncConnection::from(channel));
            }
        }
    }

    // Sandboxes may hide `org.maliit.server` behind a filtered session bus; the private socket
    // under the runtime directory is stable and directly accessible to the same user.
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) else {
        return Err("the session bus has no Maliit address and XDG_RUNTIME_DIR is unset".into());
    };
    let socket = PathBuf::from(runtime).join("maliit-server/dbus-socket");
    let address = format!("unix:path={}", socket.to_string_lossy());
    let channel = Channel::open_private(address.as_str())
        .map_err(|error| format!("{}: {error}", socket.display()))?;
    Ok(SyncConnection::from(channel))
}

fn execute_call(connection: &SyncConnection, call: &ServerCall) -> Result<(), dbus::Error> {
    let proxy = connection.with_proxy(SERVER_NAME, SERVER_PATH, CALL_TIMEOUT);
    match call {
        ServerCall::Activate => proxy.method_call(SERVER_INTERFACE, "activateContext", ()),
        ServerCall::Show => proxy.method_call(SERVER_INTERFACE, "showInputMethod", ()),
        ServerCall::Hide => proxy.method_call(SERVER_INTERFACE, "hideInputMethod", ()),
        ServerCall::Reset => proxy.method_call(SERVER_INTERFACE, "reset", ()),
        ServerCall::UpdateWidget { info, focus_changed } => proxy.method_call(
            SERVER_INTERFACE,
            "updateWidgetInformation",
            (widget_properties(info), *focus_changed),
        ),
    }
}

fn prop<T: RefArg + 'static>(value: T) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(value) as Box<dyn RefArg>)
}

fn widget_properties(info: &WidgetInfo) -> PropMap {
    let mut map = PropMap::new();
    map.insert("focusState".into(), prop(info.focus));
    if !info.focus {
        return map;
    }

    if let Some((x, y, width, height)) = info.cursor {
        map.insert("cursorRectangle".into(), prop((x, y, width.max(1), height.max(1))));
    }
    map.insert("contentType".into(), prop(0i32));
    map.insert("hiddenText".into(), prop(info.hidden_text));
    map.insert("predictionEnabled".into(), prop(info.prediction_enabled));
    map.insert("autocapitalizationEnabled".into(), prop(info.autocapitalization_enabled));
    map.insert("correctionEnabled".into(), prop(info.correction_enabled));
    map.insert("maliit-inputmethod-hints".into(), prop(info.hints));
    map.insert("enterKeyType".into(), prop(0i32));
    map.insert("winId".into(), prop(0u64));
    map.insert("toolbarId".into(), prop(0i32));
    map
}

/// Turn one D-Bus method call from Maliit into a queued input event.
fn collect_event(message: &dbus::Message, incoming: &Mutex<VecDeque<InputEvent>>) {
    let Some(member) = message.member() else { return };
    let member = member.to_string();
    let event = match member.as_str() {
        "commitString" => match message.read_all::<(String, i32, i32, i32)>() {
            Ok((text, _replace_start, _replace_length, _cursor)) => InputEvent::Commit(text),
            Err(error) => {
                warn!("Maliit sent an invalid commitString: {error}");
                return;
            },
        },
        "updatePreedit" => {
            match message.read_all::<(String, Vec<(i32, i32, i32)>, i32, i32, i32)>() {
                Ok((text, _formats, _replace_start, _replace_length, cursor)) => {
                    InputEvent::Preedit { cursor: utf16_cursor_range(&text, cursor), text }
                },
                Err(error) => {
                    warn!("Maliit sent an invalid updatePreedit: {error}");
                    return;
                },
            }
        },
        "keyEvent" => match message.read_all::<(i32, i32, i32, String, bool, i32, u8)>() {
            Ok((key_type, key, _modifiers, text, auto_repeat, _count, request_type)) => {
                // Maliit::EventRequestSignalOnly = 1: the input method already handled the key,
                // so the application must not receive it.
                if request_type == 1 {
                    return;
                }
                InputEvent::Key { key_type, key, text, auto_repeat }
            },
            Err(error) => {
                warn!("Maliit sent an invalid keyEvent: {error}");
                return;
            },
        },
        "updateInputMethodArea" => match message.read_all::<(i32, i32, i32, i32)>() {
            Ok((x, y, width, height)) => InputEvent::Area { x, y, width, height },
            Err(error) => {
                warn!("Maliit sent an invalid updateInputMethodArea: {error}");
                return;
            },
        },
        "imInitiatedHide" => InputEvent::Hide,
        "activationLostEvent" => InputEvent::ActivationLost,
        other => {
            debug!("Maliit sent an unhandled method {other}");
            return;
        },
    };

    if let Ok(mut queue) = incoming.lock() {
        queue.push_back(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbus::arg::prop_cast;
    use std::collections::VecDeque;

    #[test]
    fn widget_properties_match_the_maliit_state_map() {
        let cursor = (10, 20, 100, 30);
        let target = Target { purpose: ImePurpose::Normal, cursor: Some(cursor) };
        let map = widget_properties(&WidgetInfo::for_target(&target));
        assert_eq!(prop_cast::<bool>(&map, "focusState"), Some(&true));
        assert_eq!(prop_cast::<bool>(&map, "hiddenText"), Some(&false));
        assert_eq!(prop_cast::<bool>(&map, "predictionEnabled"), Some(&true));
        assert_eq!(prop_cast::<i32>(&map, "maliit-inputmethod-hints"), Some(&0));
        let rect: Option<&(i32, i32, i32, i32)> = prop_cast(&map, "cursorRectangle");
        assert_eq!(rect, Some(&cursor));

        let password = Target { purpose: ImePurpose::Password, cursor: Some(cursor) };
        let password_map = widget_properties(&WidgetInfo::for_target(&password));
        assert_eq!(prop_cast::<bool>(&password_map, "hiddenText"), Some(&true));
        assert!(prop_cast::<(i32, i32, i32, i32)>(&password_map, "cursorRectangle").is_none());
        assert_eq!(prop_cast::<bool>(&password_map, "predictionEnabled"), Some(&false));

        let lost = widget_properties(&WidgetInfo::focus_lost());
        assert_eq!(prop_cast::<bool>(&lost, "focusState"), Some(&false));
        assert!(prop_cast::<bool>(&lost, "hiddenText").is_none());
    }

    fn context_call(member: &str) -> dbus::Message {
        dbus::Message::new_method_call(CONTEXT_NAME, CONTEXT_PATH, CONTEXT_NAME, member).unwrap()
    }

    #[test]
    fn collect_event_reads_commit_and_preedit() {
        let queue = Mutex::new(VecDeque::new());
        let commit =
            context_call("commitString").append1("hello").append1(0i32).append1(0i32).append1(5i32);
        collect_event(&commit, &queue);
        assert_eq!(queue.lock().unwrap().pop_front(), Some(InputEvent::Commit("hello".into())));

        let preedit = context_call("updatePreedit")
            .append1("ab")
            .append1(Vec::<(i32, i32, i32)>::new())
            .append1(0i32)
            .append1(0i32)
            .append1(1i32);
        collect_event(&preedit, &queue);
        assert_eq!(
            queue.lock().unwrap().pop_front(),
            Some(InputEvent::Preedit { text: "ab".into(), cursor: Some((1, 1)) })
        );
    }

    #[test]
    fn collect_event_reads_qt_key_events_and_skips_signal_only_requests() {
        let queue = Mutex::new(VecDeque::new());
        let message = |request_type: u8| {
            context_call("keyEvent")
                .append1(6i32)
                .append1(0x01_000004i32)
                .append1(0i32)
                .append1("")
                .append1(false)
                .append1(1i32)
                .append1(request_type)
        };
        collect_event(&message(0), &queue);
        assert_eq!(
            queue.lock().unwrap().pop_front(),
            Some(InputEvent::Key {
                key_type: 6,
                key: 0x01_000004,
                text: String::new(),
                auto_repeat: false,
            })
        );

        collect_event(&message(1), &queue);
        assert!(queue.lock().unwrap().is_empty());
    }

    #[test]
    fn collect_event_reads_area_and_hide_callbacks() {
        let queue = Mutex::new(VecDeque::new());
        let area = context_call("updateInputMethodArea")
            .append1(0i32)
            .append1(1129i32)
            .append1(720i32)
            .append1(471i32);
        collect_event(&area, &queue);
        assert_eq!(
            queue.lock().unwrap().pop_front(),
            Some(InputEvent::Area { x: 0, y: 1129, width: 720, height: 471 })
        );

        let hide = context_call("imInitiatedHide");
        collect_event(&hide, &queue);
        assert_eq!(queue.lock().unwrap().pop_front(), Some(InputEvent::Hide));
    }
}
