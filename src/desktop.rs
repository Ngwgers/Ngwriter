//! Wayland desktop integration primitives.
//!
//! The overlay is configured as a passive layer surface. Portal registration is
//! kept as an async capability probe because the compositor owns shortcut UI.

use gtk::prelude::*;
use gtk::{ApplicationWindow, Button, GestureDrag};
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

// The transparent layer includes the full shadow falloff. Keeping this budget
// larger than the visible button prevents the compositor from clipping the
// inverse-distance shadow at the surface edge.
const OVERLAY_SIZE: i32 = 112;
const BUTTON_SIZE: i32 = 56;
const BUTTON_MARGIN: i32 = (OVERLAY_SIZE - BUTTON_SIZE) / 2;
const DRAG_THRESHOLD: f64 = 6.0;
const INITIAL_RIGHT_MARGIN: i32 = 24;
const INITIAL_TOP_MARGIN: i32 = 96;

thread_local! {
  static OVERLAY_MARGINS: RefCell<HashMap<usize, Rc<Cell<(i32, i32)>>>> = RefCell::new(HashMap::new());
}

/// Visual states exposed to the editor so status feedback stays consistent
/// between the main window and the desktop overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayState {
  Idle,
  Saving,
  Pushing,
  Success,
  Failure,
  Changed,
}

/// Set the symbolic icon, color and spinner for one overlay state. The helper
/// intentionally accepts the existing `Button` returned by `overlay_button`,
/// so callers can adopt it without changing their window setup.
pub fn set_overlay_state(button: &Button, state: OverlayState) {
  button.remove_css_class("success");
  button.remove_css_class("error");
  button.remove_css_class("changed");
  button.remove_css_class("busy");

  let (icon_name, spinning, class_name, tooltip) = match state {
    OverlayState::Idle => ("document-edit-symbolic", false, None, "Ngwriter 速记"),
    OverlayState::Saving => ("document-save-symbolic", true, Some("busy"), "保存中"),
    OverlayState::Pushing => ("cloud-upload-symbolic", true, Some("busy"), "推送中"),
    OverlayState::Success => ("emblem-ok-symbolic", false, Some("success"), "推送成功"),
    OverlayState::Failure => ("dialog-error-symbolic", false, Some("error"), "推送失败"),
    OverlayState::Changed => ("go-down-symbolic", true, Some("changed"), "有新改动"),
  };
  if let Some(class_name) = class_name {
    button.add_css_class(class_name);
  }
  button.set_tooltip_text(Some(tooltip));

  button.set_opacity(1.0);
  let content = gtk::Overlay::new();
  let icon = gtk::Image::from_icon_name(symbolic_icon(icon_name));
  icon.set_pixel_size(24);
  content.set_child(Some(&icon));
  if spinning {
    let color = if state == OverlayState::Changed {
      (0.35, 0.68, 1.0)
    } else {
      (0.25, 0.82, 0.42)
    };
    content.add_overlay(&animated_ring(state == OverlayState::Changed, color));
  }
  button.set_child(Some(&content));
  if matches!(state, OverlayState::Success | OverlayState::Failure) {
    install_feedback_pulse(
      button,
      if state == OverlayState::Success {
        "success"
      } else {
        "error"
      },
    );
  }
}

fn animated_ring(reverse: bool, color: (f64, f64, f64)) -> gtk::DrawingArea {
  let ring = gtk::DrawingArea::new();
  ring.set_content_width(BUTTON_SIZE);
  ring.set_content_height(BUTTON_SIZE);
  ring.set_halign(gtk::Align::Fill);
  ring.set_valign(gtk::Align::Fill);
  ring.add_css_class("ngwriter-overlay-spinner");

  let phase = Rc::new(Cell::new(0.0));
  let phase_for_draw = Rc::clone(&phase);
  ring.set_draw_func(move |_, context, width, height| {
    let cx = f64::from(width) / 2.0;
    let cy = f64::from(height) / 2.0;
    let radius = (f64::from(width.min(height)) / 2.0 - 4.0).max(1.0);
    let segments = 12;
    context.set_line_width(2.4);
    context.set_line_cap(gtk::cairo::LineCap::Round);
    for index in 0..segments {
      let fade = 0.16 + 0.84 * (index as f64 / segments as f64);
      let start = phase_for_draw.get() + index as f64 * std::f64::consts::TAU / segments as f64;
      context.set_source_rgba(color.0, color.1, color.2, fade);
      context.arc(cx, cy, radius, start, start + 0.30);
      let _ = context.stroke();
    }
  });

  let last_frame = Rc::new(Cell::new(None::<i64>));
  let phase_for_tick = Rc::clone(&phase);
  let last_frame_for_tick = Rc::clone(&last_frame);
  ring.add_tick_callback(move |widget, frame_clock| {
    let now = frame_clock.frame_time();
    let delta = last_frame_for_tick
      .replace(Some(now))
      .map(|previous| ((now - previous).max(0) as f64) / 1_000_000.0)
      .unwrap_or(0.0)
      .min(0.1);
    let direction = if reverse { -1.0 } else { 1.0 };
    phase_for_tick.set(
      (phase_for_tick.get() + direction * delta * std::f64::consts::TAU * 0.9)
        .rem_euclid(std::f64::consts::TAU),
    );
    widget.queue_draw();
    gtk::glib::ControlFlow::Continue
  });
  ring
}

fn install_feedback_pulse(button: &Button, class_name: &'static str) {
  let start = Rc::new(Cell::new(None::<i64>));
  let start_for_tick = Rc::clone(&start);
  button.add_tick_callback(move |widget, frame_clock| {
    if !widget.has_css_class(class_name) {
      widget.set_opacity(1.0);
      return gtk::glib::ControlFlow::Break;
    }
    let now = frame_clock.frame_time();
    let origin = start_for_tick.get().unwrap_or_else(|| {
      start_for_tick.set(Some(now));
      now
    });
    let elapsed = (now - origin).max(0) as f64 / 1_000_000.0;
    let pulse = (elapsed * std::f64::consts::TAU / 1.2).sin().abs();
    widget.set_opacity(0.86 + pulse * 0.14);
    gtk::glib::ControlFlow::Continue
  });
}

fn symbolic_icon(preferred: &str) -> &str {
  const FALLBACKS: [&str; 4] = [
    "document-edit-symbolic",
    "document-new-symbolic",
    "document-symbolic",
    "image-missing-symbolic",
  ];
  let Some(display) = gtk::gdk::Display::default() else {
    return preferred;
  };
  let theme = gtk::IconTheme::for_display(&display);
  if theme.has_icon(preferred) {
    return preferred;
  }
  FALLBACKS
    .into_iter()
    .find(|icon| theme.has_icon(icon))
    .unwrap_or(FALLBACKS[0])
}

/// Pick the side on which a popover should open. The layer surface is anchored
/// to the top edge, so the available horizontal space is determined by its
/// current right margin and the monitor width.
pub fn menu_side(button: &Button) -> gtk::PositionType {
  let right_margin = OVERLAY_MARGINS
    .with(|margins| {
      margins
        .borrow()
        .get(&(button.as_ptr() as usize))
        .map(|m| m.get().0)
    })
    .unwrap_or(INITIAL_RIGHT_MARGIN);
  let Some(surface) = button
    .root()
    .and_then(|root| root.native())
    .and_then(|native| native.surface())
  else {
    return gtk::PositionType::Left;
  };
  let display = surface.display();
  let Some(monitor) = display.monitor_at_surface(&surface) else {
    return gtk::PositionType::Left;
  };
  if right_margin < monitor.geometry().width() / 2 {
    gtk::PositionType::Left
  } else {
    gtk::PositionType::Right
  }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Capabilities {
  pub wayland: bool,
  pub layer_shell: bool,
}

impl Capabilities {
  /// Detect support without initializing a layer surface or opening portal UI.
  pub fn detect() -> Self {
    let wayland =
      gtk::gdk::Display::default().is_some_and(|display| display.backend().is_wayland());
    let layer_shell = wayland && unsafe { gtk_layer_is_supported() } != 0;
    Self {
      wayland,
      layer_shell,
    }
  }
}

/// Turn a window into a small, top-right, non-focusable overlay button.
/// Call before presenting the window. Returns false outside Wayland or when
/// the compositor does not advertise wlr-layer-shell.
pub fn configure_overlay(window: &ApplicationWindow) -> bool {
  if !Capabilities::detect().layer_shell {
    return false;
  }

  unsafe {
    gtk_layer_init_for_window(window.as_ptr().cast());
    gtk_layer_set_layer(window.as_ptr().cast(), 3); // overlay
    gtk_layer_set_anchor(window.as_ptr().cast(), 1, 1); // right
    gtk_layer_set_anchor(window.as_ptr().cast(), 2, 1); // top
    gtk_layer_set_margin(window.as_ptr().cast(), 1, INITIAL_RIGHT_MARGIN);
    gtk_layer_set_margin(window.as_ptr().cast(), 2, INITIAL_TOP_MARGIN);
    gtk_layer_set_exclusive_zone(window.as_ptr().cast(), 0);
    gtk_layer_set_keyboard_mode(window.as_ptr().cast(), 0); // none
  }
  // Keep a small transparent margin around the button for its shadow. The
  // input region installed below removes that margin from pointer hit testing.
  window.set_default_size(OVERLAY_SIZE, OVERLAY_SIZE);
  window.set_size_request(OVERLAY_SIZE, OVERLAY_SIZE);
  window.set_resizable(false);
  window.set_overflow(gtk::Overflow::Visible);
  window.add_css_class("ngwriter-layer-surface");
  window.connect_realize(|window| set_circular_input_region(window));
  true
}

/// Construct the first overlay control. The caller supplies app behavior so the
/// desktop module stays independent of editor state.
pub fn overlay_button(_label: &str, activate: impl Fn() + 'static) -> Button {
  install_overlay_style();
  let button = Button::new();
  let icon = gtk::Image::from_icon_name(symbolic_icon("document-edit-symbolic"));
  icon.set_pixel_size(24);
  button.set_child(Some(&icon));
  button.add_css_class("circular");
  button.add_css_class("ngwriter-overlay-button");
  button.set_overflow(gtk::Overflow::Hidden);
  button.set_size_request(BUTTON_SIZE, BUTTON_SIZE);
  button.set_margin_top(BUTTON_MARGIN);
  button.set_margin_bottom(BUTTON_MARGIN);
  button.set_margin_start(BUTTON_MARGIN);
  button.set_margin_end(BUTTON_MARGIN);
  button.set_halign(gtk::Align::Center);
  button.set_valign(gtk::Align::Center);
  button.set_tooltip_text(Some("Ngwriter 速记"));
  button.connect_clicked(move |_| activate());

  // GtkButton's own click gesture can still receive a release after a drag.
  // Claiming the gesture once the pointer crosses the threshold keeps a move
  // from unexpectedly opening the editor.
  let drag = GestureDrag::new();
  let margins = Rc::new(Cell::new((INITIAL_RIGHT_MARGIN, INITIAL_TOP_MARGIN)));
  OVERLAY_MARGINS.with(|all| {
    all
      .borrow_mut()
      .insert(button.as_ptr() as usize, Rc::clone(&margins));
  });
  let drag_origin = Rc::new(Cell::new((INITIAL_RIGHT_MARGIN, INITIAL_TOP_MARGIN)));
  let dragged = Rc::new(Cell::new(false));
  let origin_state = Rc::clone(&drag_origin);
  let margin_state = Rc::clone(&margins);
  let dragged_begin = Rc::clone(&dragged);
  drag.connect_drag_begin(move |_, _, _| {
    dragged_begin.set(false);
    origin_state.set(margin_state.get());
  });
  let update_origin = Rc::clone(&drag_origin);
  let dragged_update = Rc::clone(&dragged);
  let button_for_drag = button.clone();
  drag.connect_drag_update(move |gesture, offset_x, offset_y| {
    let Some(widget) = gesture.widget() else {
      return;
    };
    let Some(window) = widget.root().and_downcast::<ApplicationWindow>() else {
      return;
    };
    if !dragged_update.get() && (offset_x * offset_x + offset_y * offset_y).sqrt() >= DRAG_THRESHOLD
    {
      dragged_update.set(true);
      let _ = gesture.set_state(gtk::EventSequenceState::Claimed);
      button_for_drag.add_css_class("dragging");
    }
    // Layer surfaces do not support xdg_toplevel.move. Move this top/right
    // anchored surface by adjusting its layer-shell margins while dragging.
    let (right, top) = update_origin.get();
    let (max_right, max_top) = overlay_margin_limits(&window);
    let next_right = (right as f64 - offset_x).clamp(0.0, max_right as f64) as i32;
    let next_top = (top as f64 + offset_y).clamp(0.0, max_top as f64) as i32;
    unsafe {
      gtk_layer_set_margin(window.as_ptr().cast(), 1, next_right);
      gtk_layer_set_margin(window.as_ptr().cast(), 2, next_top);
    }
  });
  let end_origin = Rc::clone(&drag_origin);
  let end_margins = Rc::clone(&margins);
  let dragged_end = Rc::clone(&dragged);
  let button_after_drag = button.clone();
  drag.connect_drag_end(move |gesture, offset_x, offset_y| {
    let (right, top) = end_origin.get();
    let Some(window) = gesture
      .widget()
      .and_then(|widget| widget.root())
      .and_downcast::<ApplicationWindow>()
    else {
      return;
    };
    let (max_right, max_top) = overlay_margin_limits(&window);
    end_margins.set((
      (right as f64 - offset_x).clamp(0.0, max_right as f64) as i32,
      (top as f64 + offset_y).clamp(0.0, max_top as f64) as i32,
    ));
    if dragged_end.replace(false) {
      // Re-enable after GtkButton has processed the release event. This is
      // what separates a drag from a click without changing the public API.
      let button = button_after_drag.clone();
      gtk::glib::idle_add_local_once(move || button.remove_css_class("dragging"));
    }
  });
  button.add_controller(drag);
  button
}

fn install_overlay_style() {
  let Some(display) = gtk::gdk::Display::default() else {
    return;
  };
  let provider = gtk::CssProvider::new();
  provider.load_from_string(
    ".ngwriter-layer-surface { background: transparent; box-shadow: none; }\
     .ngwriter-overlay-button { min-width: 56px; min-height: 56px; padding: 0;\
       border-radius: 50%; background: @accent_bg_color; color: @accent_fg_color;\
       box-shadow: 0 1px 2px alpha(@window_fg_color, 0.34),\
                   0 3px 8px alpha(@window_fg_color, 0.20),\
                   0 8px 18px alpha(@window_fg_color, 0.08); }\
     .ngwriter-overlay-button:hover { background: alpha(@accent_bg_color, 0.82); }\
     .ngwriter-overlay-button.success { background: alpha(@success_color, 0.96);\
       color: @light_1; box-shadow: 0 1px 2px alpha(@success_color, 0.62),\
                   0 4px 10px alpha(@success_color, 0.36),\
                   0 8px 18px alpha(@success_color, 0.18); }\
     .ngwriter-overlay-button.error { background: alpha(@error_color, 0.96);\
       color: @light_1; box-shadow: 0 1px 2px alpha(@error_color, 0.62),\
                   0 4px 10px alpha(@error_color, 0.36),\
                   0 8px 18px alpha(@error_color, 0.18); }\
     .ngwriter-overlay-button.changed { background: @window_bg_color;\
       color: @window_fg_color; box-shadow: 0 1px 2px alpha(@accent_bg_color, 0.48),\
                   0 4px 10px alpha(@accent_bg_color, 0.28),\
                   0 10px 20px alpha(@accent_bg_color, 0.14); }\
     .ngwriter-overlay-button.busy { background: @window_bg_color; color: @window_fg_color; }\
     .ngwriter-overlay-spinner { min-width: 56px; min-height: 56px; opacity: 0.9; }\
     .ngwriter-overlay-spinner.reverse { color: @accent_fg_color; }\
     .ngwriter-overlay-button image { -gtk-icon-size: 24px; }",
  );
  gtk::style_context_add_provider_for_display(
    &display,
    &provider,
    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
  );
}

fn overlay_margin_limits(window: &ApplicationWindow) -> (i32, i32) {
  let Some(surface) = window.surface() else {
    return (0, 0);
  };
  let Some(monitor) = surface.display().monitor_at_surface(&surface) else {
    return (0, 0);
  };
  let geometry = monitor.geometry();
  (
    (geometry.width() - OVERLAY_SIZE).max(0),
    (geometry.height() - OVERLAY_SIZE).max(0),
  )
}

/// Restrict pointer events to the visible circular control. GTK's widget clip
/// only affects rendering, so the Wayland surface needs a matching Cairo
/// region to avoid an invisible square stealing input around the ball.
fn set_circular_input_region(window: &ApplicationWindow) {
  let Some(surface) = window.surface() else {
    return;
  };
  let center = OVERLAY_SIZE / 2;
  let radius = BUTTON_SIZE / 2;
  let mut rows = Vec::with_capacity((radius * 2 + 1) as usize);
  for y in (center - radius)..=(center + radius) {
    let dy = y - center;
    let half_width = (((radius * radius - dy * dy).max(0)) as f64).sqrt() as i32;
    rows.push(gtk::cairo::RectangleInt::new(
      center - half_width,
      y,
      half_width * 2 + 1,
      1,
    ));
  }
  let region = gtk::cairo::Region::create_rectangles(&rows);
  surface.set_input_region(Some(&region));
}

#[derive(Debug)]
pub enum PortalError {
  Registry(String),
  Unavailable(String),
  Bind(String),
  Response(String),
}

impl fmt::Display for PortalError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Registry(message) => write!(f, "桌面应用登记失败：{message}"),
      Self::Unavailable(message) => write!(f, "快捷键 Portal 不可用：{message}"),
      Self::Bind(message) => write!(f, "快捷键注册失败：{message}"),
      Self::Response(message) => write!(f, "快捷键注册被取消或拒绝：{message}"),
    }
  }
}

impl std::error::Error for PortalError {}

fn host_registration_error(message: &str) -> String {
  if message.contains("App info not found") {
    return format!(
      "未找到桌面应用条目 org.ngwriter.Ngwriter.desktop；安装 Ngwriter 桌面条目后才能注册全局快捷键（原始错误：{message}）"
    );
  }
  message.to_owned()
}

/// Register the application's three actions with the XDG GlobalShortcuts
/// portal. The caller should retain the returned session and consume
/// `portal.receive_activated()` on its async runtime to dispatch actions.
#[cfg(feature = "portal")]
pub async fn register_shortcuts() -> Result<
  (
    ashpd::desktop::global_shortcuts::GlobalShortcuts,
    ashpd::desktop::Session<ashpd::desktop::global_shortcuts::GlobalShortcuts>,
  ),
  PortalError,
> {
  let app_id = "org.ngwriter.Ngwriter"
    .parse::<ashpd::AppID>()
    .map_err(|error| PortalError::Registry(error.to_string()))?;
  ashpd::register_host_app(app_id)
    .await
    .map_err(|error| PortalError::Registry(host_registration_error(&error.to_string())))?;

  use ashpd::desktop::CreateSessionOptions;
  use ashpd::desktop::global_shortcuts::{
    BindShortcutsOptions, GlobalShortcuts, ListShortcutsOptions, NewShortcut,
  };

  let portal = GlobalShortcuts::new()
    .await
    .map_err(|error| PortalError::Unavailable(error.to_string()))?;
  let session = portal
    .create_session(CreateSessionOptions::default())
    .await
    .map_err(|error| PortalError::Unavailable(error.to_string()))?;
  let actions = [
    (
      "capture",
      NewShortcut::new("capture", "显示速记窗口").preferred_trigger("CTRL+ALT+N"),
    ),
    (
      "new-note",
      NewShortcut::new("new-note", "新建速记").preferred_trigger("CTRL+ALT+SHIFT+N"),
    ),
    (
      "manage",
      NewShortcut::new("manage", "打开管理面板").preferred_trigger("CTRL+ALT+M"),
    ),
  ];

  // Portal bindings survive the short-lived portal session. Reuse them on
  // subsequent application launches instead of issuing BindShortcuts again,
  // which can prompt the user every time and fail when they dismiss it.
  let previous_request = portal
    .list_shortcuts(&session, ListShortcutsOptions::default())
    .await
    .map_err(|error| PortalError::Bind(format!("无法读取已有快捷键：{error}")))?;
  let previous = previous_request
    .response()
    .map_err(|error| PortalError::Response(format!("读取已有快捷键失败：{error}")))?;
  let mut registered = previous
    .shortcuts()
    .iter()
    .map(|shortcut| {
      (
        shortcut.id().to_owned(),
        shortcut.trigger_description().to_owned(),
      )
    })
    .collect::<Vec<_>>();
  let missing = missing_shortcut_ids(&registered);
  if !missing.is_empty() {
    let missing_actions = actions
      .iter()
      .filter(|(id, _)| missing.iter().any(|missing_id| missing_id.as_str() == *id))
      .map(|(_, action)| action.clone())
      .collect::<Vec<_>>();
    let request = portal
      .bind_shortcuts(
        &session,
        &missing_actions,
        None,
        BindShortcutsOptions::default(),
      )
      .await
      .map_err(|error| PortalError::Bind(error.to_string()))?;
    let bound = request
      .response()
      .map_err(|error| PortalError::Response(error.to_string()))?;
    registered.extend(bound.shortcuts().iter().map(|shortcut| {
      (
        shortcut.id().to_owned(),
        shortcut.trigger_description().to_owned(),
      )
    }));
  }

  let missing = missing_shortcut_ids(&registered);
  if !missing.is_empty() {
    let existing = registered
      .iter()
      .filter(|(_, trigger)| !trigger.is_empty())
      .map(|(id, trigger)| format!("{id} ({trigger})"))
      .collect::<Vec<_>>();
    let existing_text = if existing.is_empty() {
      "没有已启用绑定".to_owned()
    } else {
      format!("已启用：{}", existing.join("、"))
    };
    return Err(PortalError::Bind(format!(
      "缺少 {}；{}。请在桌面快捷键设置中检查 Ngwriter 的绑定，或重试授权。",
      missing.join("、"),
      existing_text
    )));
  }

  Ok((portal, session))
}

fn missing_shortcut_ids(registered: &[(String, String)]) -> Vec<String> {
  ["capture", "new-note", "manage"]
    .iter()
    .filter(|expected| !registered.iter().any(|(id, _)| id.as_str() == **expected))
    .map(|id| (*id).to_owned())
    .collect()
}

#[cfg(test)]
mod shortcut_tests {
  use super::{host_registration_error, missing_shortcut_ids};

  #[test]
  fn reports_only_missing_portal_shortcuts() {
    let registered = vec![
      ("capture".to_owned(), "Ctrl+Alt+N".to_owned()),
      ("manage".to_owned(), "Ctrl+Alt+M".to_owned()),
    ];
    assert_eq!(missing_shortcut_ids(&registered), ["new-note"]);
  }

  #[test]
  fn accepts_all_persisted_portal_shortcuts() {
    let registered = vec![
      ("capture".to_owned(), "Ctrl+Alt+N".to_owned()),
      ("new-note".to_owned(), "Ctrl+Alt+Shift+N".to_owned()),
      ("manage".to_owned(), "Ctrl+Alt+M".to_owned()),
    ];
    assert!(missing_shortcut_ids(&registered).is_empty());
  }

  #[test]
  fn explains_when_portal_cannot_find_the_desktop_entry() {
    let message = host_registration_error(
      "Could not register app ID: App info not found for 'org.ngwriter.Ngwriter'",
    );
    assert!(message.contains("org.ngwriter.Ngwriter.desktop"));
    assert!(message.contains("安装 Ngwriter 桌面条目"));
  }
}

#[link(name = "gtk4-layer-shell")]
unsafe extern "C" {
  fn gtk_layer_is_supported() -> i32;
  fn gtk_layer_init_for_window(window: *mut gtk::ffi::GtkWindow);
  fn gtk_layer_set_layer(window: *mut gtk::ffi::GtkWindow, layer: i32);
  fn gtk_layer_set_anchor(window: *mut gtk::ffi::GtkWindow, edge: i32, anchor: i32);
  fn gtk_layer_set_margin(window: *mut gtk::ffi::GtkWindow, edge: i32, margin: i32);
  fn gtk_layer_set_exclusive_zone(window: *mut gtk::ffi::GtkWindow, zone: i32);
  fn gtk_layer_set_keyboard_mode(window: *mut gtk::ffi::GtkWindow, mode: i32);
}
