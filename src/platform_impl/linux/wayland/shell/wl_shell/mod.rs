//! `wl_shell` top-level windows.
//!
//! `wl_shell` is the pre-XDG desktop shell. Aurora 5.1's compositor does not advertise
//! `xdg_wm_base`, so this is the only way to map a normal window there. The protocol has no
//! decorations, no minimum or maximum size hints, and no window menu; the wrapper reports those
//! limitations instead of pretending the request worked.

mod window;

pub use window::WlShellWindow;

use sctk::error::GlobalError;
use sctk::globals::{GlobalData, ProvidesBoundGlobal};
use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::client::protocol::wl_shell;
use sctk::reexports::client::protocol::wl_shell_surface;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{delegate_dispatch, Connection, Dispatch, Proxy, QueueHandle};
use tracing::{debug, warn};

use crate::platform_impl::wayland::state::WinitState;

/// The `wl_shell` global.
#[derive(Debug, Clone)]
pub struct WlShell {
    wl_shell: wl_shell::WlShell,
}

impl WlShell {
    /// Bind the `wl_shell` global.
    pub fn bind(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, BindError> {
        let wl_shell = globals.bind(queue_handle, 1..=1, GlobalData)?;
        Ok(Self { wl_shell })
    }

    /// Create an unmapped top-level window for `surface`.
    pub fn create_window(
        &self,
        surface: WlSurface,
        queue_handle: &QueueHandle<WinitState>,
    ) -> WlShellWindow {
        let data = ShellSurfaceData(surface.clone());
        let wl_shell_surface = self.wl_shell.get_shell_surface(&surface, queue_handle, data);
        WlShellWindow::new(surface, wl_shell_surface)
    }

    /// The raw global, for callers that need to name it.
    pub fn wl_shell(&self) -> &wl_shell::WlShell {
        &self.wl_shell
    }
}

impl ProvidesBoundGlobal<wl_shell::WlShell, 1> for WlShell {
    fn bound_global(&self) -> Result<wl_shell::WlShell, GlobalError> {
        Ok(self.wl_shell.clone())
    }
}

/// User data of a `wl_shell_surface`: the surface it was created for.
///
/// `wl_shell_surface` events do not carry their `wl_surface`, so every configure and close has to
/// be mapped back through this.
#[derive(Debug, Clone)]
pub struct ShellSurfaceData(pub WlSurface);

impl Dispatch<wl_shell_surface::WlShellSurface, ShellSurfaceData, WinitState> for WlShell {
    fn event(
        state: &mut WinitState,
        proxy: &wl_shell_surface::WlShellSurface,
        event: wl_shell_surface::Event,
        data: &ShellSurfaceData,
        _connection: &Connection,
        _queue_handle: &QueueHandle<WinitState>,
    ) {
        match event {
            wl_shell_surface::Event::Ping { serial } => proxy.pong(serial),
            wl_shell_surface::Event::Configure { edges: _, width, height } => {
                // A configure with a zero size only names the edges being dragged; the size is the
                // client's own until the compositor has a new one to impose.
                let width = u32::try_from(width).ok().filter(|width| *width > 0);
                let height = u32::try_from(height).ok().filter(|height| *height > 0);
                state.configure_wl_shell(&data.0, width.zip(height));
            },
            _ => debug!("unhandled wl_shell_surface event"),
        }
    }
}

impl Dispatch<wl_shell::WlShell, GlobalData, WinitState> for WlShell {
    fn event(
        _state: &mut WinitState,
        _proxy: &wl_shell::WlShell,
        _event: <wl_shell::WlShell as Proxy>::Event,
        _data: &GlobalData,
        _connection: &Connection,
        _queue_handle: &QueueHandle<WinitState>,
    ) {
        // `wl_shell` itself defines no events.
        warn!("unexpected wl_shell event");
    }
}

delegate_dispatch!(WinitState: [wl_shell_surface::WlShellSurface: ShellSurfaceData] => WlShell);
delegate_dispatch!(WinitState: [wl_shell::WlShell: GlobalData] => WlShell);
