//! The top-level shell a window is created from.
//!
//! Desktop Wayland has `xdg_wm_base`; Aurora 5.1 (Lipstick with QtWayland 5.6) has only the
//! deprecated `wl_shell`, plus Qt's `qt_surface_extension` for its window state. Both protocols are
//! compiled in and the shell is chosen at runtime: `xdg_wm_base` when the compositor advertises it,
//! `wl_shell` as the fallback. That keeps the desktop path byte-for-byte the one it had and lets
//! the same winit build run on the tablet.

pub mod wl_shell;

use sctk::reexports::client::globals::GlobalList;
use sctk::reexports::client::protocol::wl_output::WlOutput;
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::QueueHandle;
use sctk::reexports::protocols::xdg::shell::client::xdg_surface::XdgSurface;
use sctk::shell::xdg::window::{DecorationMode, Window as XdgWindow, WindowDecorations};
use sctk::shell::xdg::{XdgShell, XdgSurface as XdgSurfaceExt};
use sctk::shell::WaylandSurface;
use tracing::debug;

use crate::platform_impl::wayland::state::WinitState;
use crate::window::ResizeDirection;

pub use wl_shell::WlShell;

/// The shell protocol the compositor offers.
#[derive(Debug)]
pub enum Shell {
    /// `xdg_wm_base`, the desktop protocol.
    Xdg(XdgShell),
    /// `wl_shell`, the protocol Aurora 5.1 still uses.
    Wl(WlShell),
}

impl Shell {
    /// Bind `xdg_wm_base`, falling back to `wl_shell` when it is absent.
    pub fn bind(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, sctk::reexports::client::globals::BindError> {
        match XdgShell::bind(globals, queue_handle) {
            Ok(shell) => Ok(Shell::Xdg(shell)),
            Err(error) => {
                tracing::warn!(
                    "xdg_wm_base is not available ({error:?}), falling back to the deprecated \
                     wl_shell protocol"
                );
                WlShell::bind(globals, queue_handle).map(Shell::Wl)
            },
        }
    }

    /// Create an unmapped top-level window on `surface`.
    pub fn create_window(
        &self,
        surface: WlSurface,
        decorations: WindowDecorations,
        queue_handle: &QueueHandle<WinitState>,
    ) -> ShellWindow {
        match self {
            Shell::Xdg(shell) => {
                ShellWindow::Xdg(shell.create_window(surface, decorations, queue_handle))
            },
            Shell::Wl(shell) => ShellWindow::Wl(shell.create_window(surface, queue_handle)),
        }
    }
}

/// A top-level window of either shell.
///
/// The methods that `wl_shell` cannot express log and do nothing; the callers in `window` report
/// the unsupported operation where the public API can carry a result, and the rest is a protocol
/// limitation, not a silent success this crate could observe.
#[derive(Debug, Clone)]
pub enum ShellWindow {
    /// An `xdg_toplevel` window.
    Xdg(XdgWindow),
    /// A `wl_shell_surface` window.
    Wl(wl_shell::WlShellWindow),
}

impl ShellWindow {
    /// Whether this window has an `xdg_toplevel` role.
    pub fn is_xdg(&self) -> bool {
        matches!(self, ShellWindow::Xdg(_))
    }

    /// The `xdg` window, when this is one.
    pub fn xdg(&self) -> Option<&XdgWindow> {
        match self {
            ShellWindow::Xdg(window) => Some(window),
            ShellWindow::Wl(_) => None,
        }
    }

    /// The `wl_surface` backing the window.
    pub fn wl_surface(&self) -> &WlSurface {
        match self {
            ShellWindow::Xdg(window) => window.wl_surface(),
            ShellWindow::Wl(window) => window.wl_surface(),
        }
    }

    /// Commit the surface's pending state.
    pub fn commit(&self) {
        match self {
            ShellWindow::Xdg(window) => window.commit(),
            ShellWindow::Wl(window) => window.commit(),
        }
    }

    /// Set the window title.
    pub fn set_title(&self, title: &str) {
        match self {
            ShellWindow::Xdg(window) => window.set_title(title),
            ShellWindow::Wl(window) => window.set_title(title),
        }
    }

    /// Set the application id, which the compositor shows in its switcher.
    pub fn set_app_id(&self, app_id: &str) {
        match self {
            ShellWindow::Xdg(window) => window.set_app_id(app_id),
            ShellWindow::Wl(window) => window.set_app_id(app_id),
        }
    }

    /// The `xdg_toplevel`, when this is an `xdg` window.
    pub fn xdg_toplevel(
        &self,
    ) -> Option<&sctk::reexports::protocols::xdg::shell::client::xdg_toplevel::XdgToplevel> {
        self.xdg().map(|window| window.xdg_toplevel())
    }

    /// Set the minimum inner size, which only `xdg_shell` carries.
    pub fn set_min_size(&self, size: Option<(u32, u32)>) {
        match self {
            ShellWindow::Xdg(window) => window.set_min_size(size),
            ShellWindow::Wl(_) => {
                debug!("wl_shell has no minimum size request, ignoring the hint");
            },
        }
    }

    /// Set the maximum inner size, which only `xdg_shell` carries.
    pub fn set_max_size(&self, size: Option<(u32, u32)>) {
        match self {
            ShellWindow::Xdg(window) => window.set_max_size(size),
            ShellWindow::Wl(_) => {
                debug!("wl_shell has no maximum size request, ignoring the hint");
            },
        }
    }

    /// Ask the compositor to minimize the window.
    pub fn set_minimized(&self) {
        match self {
            ShellWindow::Xdg(window) => window.set_minimized(),
            ShellWindow::Wl(_) => {
                debug!("wl_shell has no minimize request, ignoring `set_minimized`");
            },
        }
    }

    /// Ask the compositor to maximize the window.
    pub fn set_maximized(&self) {
        match self {
            ShellWindow::Xdg(window) => window.set_maximized(),
            ShellWindow::Wl(window) => window.set_maximized(),
        }
    }

    /// Return the window to its normal state.
    pub fn unset_maximized(&self) {
        match self {
            ShellWindow::Xdg(window) => window.unset_maximized(),
            ShellWindow::Wl(window) => window.set_top_level(),
        }
    }

    /// Ask the compositor to make the window fullscreen on `output`.
    pub fn set_fullscreen(&self, output: Option<&WlOutput>) {
        match self {
            ShellWindow::Xdg(window) => window.set_fullscreen(output),
            ShellWindow::Wl(window) => window.set_fullscreen(output),
        }
    }

    /// Leave fullscreen.
    pub fn unset_fullscreen(&self) {
        match self {
            ShellWindow::Xdg(window) => window.unset_fullscreen(),
            ShellWindow::Wl(window) => window.set_top_level(),
        }
    }

    /// Put the window in its normal mapped state. `wl_shell` surfaces are unmapped until the
    /// client asks for a state, so this is what maps a new window.
    pub fn set_top_level(&self) {
        if let ShellWindow::Wl(window) = self {
            window.set_top_level();
        }
    }

    /// Start an interactive resize.
    pub fn resize(&self, seat: &WlSeat, serial: u32, direction: ResizeDirection) {
        match self {
            ShellWindow::Xdg(window) => window.resize(seat, serial, direction.into()),
            ShellWindow::Wl(window) => window.resize(seat, serial, direction.into()),
        }
    }

    /// Start an interactive move.
    pub fn move_(&self, seat: &WlSeat, serial: u32) {
        match self {
            ShellWindow::Xdg(window) => window.move_(seat, serial),
            ShellWindow::Wl(window) => window.move_(seat, serial),
        }
    }

    /// Show the window menu at `position`.
    pub fn show_window_menu(&self, seat: &WlSeat, serial: u32, position: (i32, i32)) {
        match self {
            ShellWindow::Xdg(window) => window.show_window_menu(seat, serial, position),
            ShellWindow::Wl(_) => {
                debug!("wl_shell has no window menu request, ignoring `show_window_menu`");
            },
        }
    }

    /// Set the buffer scale of the surface.
    pub fn set_buffer_scale(&self, scale: u32) {
        if let Err(error) = match self {
            ShellWindow::Xdg(window) => window.set_buffer_scale(scale),
            ShellWindow::Wl(window) => window.set_buffer_scale(scale),
        } {
            debug!("could not set the buffer scale to {scale}: {error:?}");
        }
    }

    /// Request server or client side decorations, which only `xdg_shell` has.
    pub fn request_decoration_mode(&self, mode: Option<DecorationMode>) {
        match self {
            ShellWindow::Xdg(window) => window.request_decoration_mode(mode),
            ShellWindow::Wl(_) => {
                debug!("wl_shell has no decoration request, ignoring `request_decoration_mode`");
            },
        }
    }

    /// Tell the compositor which part of the surface is the window's content. `wl_shell` has no
    /// equivalent request: the whole surface is the window.
    pub fn set_window_geometry(&self, x: i32, y: i32, width: i32, height: i32) {
        if let ShellWindow::Xdg(window) = self {
            window.xdg_surface().set_window_geometry(x, y, width, height);
        }
    }

    /// The `xdg_surface`, when this is an `xdg` window.
    pub fn xdg_surface(&self) -> Option<&XdgSurface> {
        self.xdg().map(|window| window.xdg_surface())
    }
}
