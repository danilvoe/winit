The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

The sections should follow the order `Added`, `Changed`, `Deprecated`,
`Removed`, and `Fixed`.

Platform specific changed should be added to the end of the section and grouped
by platform name. Common API additions should have `, implemented` at the end
for platforms where the API was initially implemented. See the following example
on how to add them:

```md
### Added

- Add `Window::turbo()`, implemented on X11, Wayland, and Web.
- On X11, add `Window::some_rare_api`.
- On X11, add `Window::even_more_rare_api`.
- On Wayland, add `Window::common_api`.
- On Windows, add `Window::some_rare_api`.
```

When the change requires non-trivial amount of work for users to comply
with it, the migration guide should be added below the entry, like:

```md
- Deprecate `Window` creation outside of `EventLoop::run`

  This was done to simply migration in the future. Consider the
  following code:

  // Code snippet.

  To migrate it we should do X, Y, and then Z, for example:

  // Code snippet.

```

The migration guide could reference other migration examples in the current
changelog entry.

## Unreleased

### Added

- On Wayland, report `HoveredFile`, `HoveredFileCancelled` and `DroppedFile` for files dragged
  onto a window, through a `wl_data_device` bound for each seat.
- On Wayland, add `ActiveEventLoopExtWayland::clipboard` and `platform::wayland::Clipboard`, which
  read and write text on the clipboard through winit's data device, so toolkits don't need to bind
  a second one.
- On Wayland, fall back to the deprecated `wl_shell` protocol when the compositor has no
  `xdg_wm_base` (Aurora OS 5.1), using Qt's `qt_surface_extension` for close and visibility
  events.
- On Wayland, add the `wayland-maliit` feature, which drives Aurora's Maliit on-screen keyboard
  over D-Bus when the compositor has no `zwp_text_input_v3`. Off by default: it needs a vendored
  `libdbus`.
- On Wayland with `wayland-maliit`, send Maliit the focused field's purpose and caret rectangle
  through `updateWidgetInformation` (hiding text and the caret for password fields), deliver
  `updatePreedit`, Qt key events and `imInitiatedHide`/`activationLostEvent`, and reconnect when
  Maliit restarts or the session bus hides its address. Add
  `WindowExtWayland::ime_keyboard_inset`, which reports the keyboard's bottom inset in logical
  points from `updateInputMethodArea`, so applications can keep content above the keyboard.
