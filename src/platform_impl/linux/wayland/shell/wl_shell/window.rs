//! The window object of `wl_shell`.
//!
//! A `wl_shell_surface` is the complete window: the compositor places the surface itself, and the
//! client chooses the surface's size by the buffers it attaches. There is no geometry request, no
//! decoration mode and no size hint.

use std::sync::Arc;

use sctk::reexports::client::protocol::wl_output::WlOutput;
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_shell_surface::{self, FullscreenMethod, WlShellSurface};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::shell::WaylandSurface;

use crate::window::ResizeDirection;

/// The compositor's preferred output refresh rate in mHz, or 0 for its own default.
///
/// `wl_shell_surface.set_fullscreen` predates the compositor knowing the output's rate; passing 0
/// lets it pick, which is what a client that does not care about tearing should send.
const DEFAULT_FRAMERATE: u32 = 0;

#[derive(Debug)]
struct WlShellWindowInner {
    surface: WlSurface,
    wl_shell_surface: WlShellSurface,
}

/// A top-level window on `wl_shell`.
#[derive(Debug, Clone)]
pub struct WlShellWindow(Arc<WlShellWindowInner>);

impl WlShellWindow {
    pub(crate) fn new(surface: WlSurface, wl_shell_surface: WlShellSurface) -> Self {
        Self(Arc::new(WlShellWindowInner { surface, wl_shell_surface }))
    }

    /// The `wl_shell_surface` role object.
    pub fn wl_shell_surface(&self) -> &WlShellSurface {
        &self.0.wl_shell_surface
    }

    /// Ask the compositor to maximize the surface.
    pub fn set_maximized(&self) {
        self.0.wl_shell_surface.set_maximized(None)
    }

    /// Ask the compositor to show the surface as a normal, mapped top-level.
    pub fn set_top_level(&self) {
        self.0.wl_shell_surface.set_toplevel()
    }

    /// Ask the compositor to make the surface fullscreen, optionally on a given output.
    pub fn set_fullscreen(&self, output: Option<&WlOutput>) {
        self.0.wl_shell_surface.set_fullscreen(
            FullscreenMethod::Default,
            DEFAULT_FRAMERATE,
            output,
        );
    }

    /// Start an interactive resize, driven by the pointer's implicit grab.
    pub fn resize(&self, seat: &WlSeat, serial: u32, edges: wl_shell_surface::Resize) {
        self.0.wl_shell_surface.resize(seat, serial, edges)
    }

    /// Start an interactive move, driven by the pointer's implicit grab.
    pub fn move_(&self, seat: &WlSeat, serial: u32) {
        self.0.wl_shell_surface._move(seat, serial)
    }

    /// Set the window title.
    pub fn set_title(&self, title: &str) {
        self.0.wl_shell_surface.set_title(title.to_owned())
    }

    /// Set the application id, which the compositor shows in its switcher.
    pub fn set_app_id(&self, app_id: &str) {
        self.0.wl_shell_surface.set_class(app_id.to_owned())
    }
}

impl WaylandSurface for WlShellWindow {
    fn wl_surface(&self) -> &WlSurface {
        &self.0.surface
    }
}

impl From<ResizeDirection> for wl_shell_surface::Resize {
    fn from(direction: ResizeDirection) -> Self {
        match direction {
            ResizeDirection::East => wl_shell_surface::Resize::Right,
            ResizeDirection::West => wl_shell_surface::Resize::Left,
            ResizeDirection::North => wl_shell_surface::Resize::Top,
            ResizeDirection::South => wl_shell_surface::Resize::Bottom,
            ResizeDirection::NorthEast => wl_shell_surface::Resize::TopRight,
            ResizeDirection::NorthWest => wl_shell_surface::Resize::TopLeft,
            ResizeDirection::SouthEast => wl_shell_surface::Resize::BottomRight,
            ResizeDirection::SouthWest => wl_shell_surface::Resize::BottomLeft,
        }
    }
}
