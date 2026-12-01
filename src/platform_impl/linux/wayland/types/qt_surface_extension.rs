//! Qt's `qt_surface_extension`, which Aurora's compositor advertises to `wl_shell` clients.
//!
//! It carries the window state `wl_shell` lacks: the compositor's close request and the window's
//! on-screen visibility. The protocol is Qt-specific; on every other compositor the global is
//! absent and this module is never used.

use sctk::error::GlobalError;
use sctk::globals::{GlobalData, ProvidesBoundGlobal};
use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{delegate_dispatch, Connection, Dispatch, Proxy, QueueHandle};
use tracing::debug;
use wayland_protocols_plasma::surface_extension::client::qt_extended_surface::Event as ExtendedSurfaceEvent;
use wayland_protocols_plasma::surface_extension::client::qt_extended_surface::QtExtendedSurface;
use wayland_protocols_plasma::surface_extension::client::qt_surface_extension::QtSurfaceExtension;

use crate::platform_impl::wayland::state::WinitState;

/// Qt's `QWindow::Visibility` value for a minimized window.
///
/// The protocol sends the enum value as a plain integer. The values are Qt's, not the protocol's:
/// hidden 0, automatic 1, windowed 2, minimized 3, maximized 4, fullscreen 5. A minimized window is
/// the only visible state that has no input focus; hidden is not focused either.
const QT_VISIBILITY_HIDDEN: i32 = 0;
const QT_VISIBILITY_MINIMIZED: i32 = 3;

/// Whether a `QWindow::Visibility` value means the window has input focus.
///
/// Hidden and minimized windows do not; every on-screen state does. The values are Qt's, and Qt
/// sends the enum as a plain integer, so the comparison must not be a bare `!=` against one
/// constant: that also counts a hidden window as focused.
fn focused_by_visibility(visible: i32) -> bool {
    visible != QT_VISIBILITY_HIDDEN && visible != QT_VISIBILITY_MINIMIZED
}

/// User data of a `qt_extended_surface`: the surface it belongs to.
#[derive(Debug, Clone)]
pub struct ExtendedSurfaceData(pub WlSurface);

/// The `qt_surface_extension` global.
#[derive(Debug, Clone)]
pub struct SurfaceExtension {
    surface_extension: QtSurfaceExtension,
}

impl SurfaceExtension {
    /// Bind the global if the compositor advertises it.
    pub fn new(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, BindError> {
        let surface_extension = globals.bind(queue_handle, 1..=1, GlobalData)?;
        Ok(Self { surface_extension })
    }

    /// Create the extended surface that reports this surface's Qt window state.
    pub fn get_extended_surface(
        &self,
        surface: &WlSurface,
        queue_handle: &QueueHandle<WinitState>,
    ) -> QtExtendedSurface {
        let data = ExtendedSurfaceData(surface.clone());
        self.surface_extension.get_extended_surface(surface, queue_handle, data)
    }
}

impl ProvidesBoundGlobal<QtSurfaceExtension, 1> for SurfaceExtension {
    fn bound_global(&self) -> Result<QtSurfaceExtension, GlobalError> {
        Ok(self.surface_extension.clone())
    }
}

impl Dispatch<QtSurfaceExtension, GlobalData, WinitState> for SurfaceExtension {
    fn event(
        _state: &mut WinitState,
        _proxy: &QtSurfaceExtension,
        _event: <QtSurfaceExtension as Proxy>::Event,
        _data: &GlobalData,
        _connection: &Connection,
        _queue_handle: &QueueHandle<WinitState>,
    ) {
        // `qt_surface_extension` itself defines no events.
        debug!("unexpected qt_surface_extension event");
    }
}

impl Dispatch<QtExtendedSurface, ExtendedSurfaceData, WinitState> for SurfaceExtension {
    fn event(
        state: &mut WinitState,
        _proxy: &QtExtendedSurface,
        event: ExtendedSurfaceEvent,
        data: &ExtendedSurfaceData,
        _connection: &Connection,
        _queue_handle: &QueueHandle<WinitState>,
    ) {
        match event {
            ExtendedSurfaceEvent::Close => state.request_close_window(&data.0),
            ExtendedSurfaceEvent::OnscreenVisibility { visible } => {
                state.set_qt_visibility(&data.0, focused_by_visibility(visible), visible);
            },
            ExtendedSurfaceEvent::SetGenericProperty { name, value } => {
                debug!("qt_extended_surface property {name} = {value:?}");
            },
            _ => debug!("unhandled qt_extended_surface event"),
        }
    }
}

delegate_dispatch!(WinitState: [QtSurfaceExtension: GlobalData] => SurfaceExtension);
delegate_dispatch!(WinitState: [QtExtendedSurface: ExtendedSurfaceData] => SurfaceExtension);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_and_minimized_windows_are_not_focused() {
        assert!(!focused_by_visibility(QT_VISIBILITY_HIDDEN));
        assert!(!focused_by_visibility(QT_VISIBILITY_MINIMIZED));
        // Automatic, windowed, maximized and fullscreen are all on screen.
        for visible in [1, 2, 4, 5] {
            assert!(focused_by_visibility(visible), "visibility {visible}");
        }
    }
}
