// Ngwriter, a tiny, focused note-taking app for Ngwg.
// Copyright (C) 2026 0xarch
// Licensed under the Anthropic Open Source License, version 1.0 (AOSL-1.0).
// See the accompanying LICENSE for the complete terms.

mod article_info;
mod capture;
mod conversion;
mod desktop;
mod explo;
mod management;
mod materials;
mod ngwg_backend;
mod preferences;
mod preview;
mod project_config;
mod storage;
mod workspace;

use adw::prelude::*;
use gtk::glib;
use gtk::{Application, ApplicationWindow, Button, Label, Orientation, ScrolledWindow, TextView};
use std::cell::Cell;
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn plain_action_row() -> adw::ActionRow {
  adw::ActionRow::builder().use_markup(false).build()
}

#[derive(Clone, Default)]
struct OverlayFeedback {
  button: Rc<RefCell<Option<Button>>>,
  generation: Rc<Cell<u64>>,
  syncing: Rc<Cell<usize>>,
  last_error: Rc<RefCell<Option<String>>>,
}

impl OverlayFeedback {
  fn set(&self, phase: desktop::OverlayState, tooltip: &str) {
    self.generation.set(self.generation.get().wrapping_add(1));
    if let Some(button) = self.button.borrow().as_ref() {
      desktop::set_overlay_state(button, phase);
      button.set_tooltip_text(Some(tooltip));
    }
  }

  fn begin(&self) {
    self.syncing.set(self.syncing.get() + 1);
    self.set(desktop::OverlayState::Saving, "保存中");
  }

  fn phase(&self, text: &str) {
    if self.syncing.get() > 0 {
      let phase = if text == "保存中" {
        desktop::OverlayState::Saving
      } else {
        desktop::OverlayState::Pushing
      };
      self.set(phase, text);
    }
  }

  fn finish(&self, text: &str, success: bool, detail: Option<&str>) {
    self.syncing.set(self.syncing.get().saturating_sub(1));
    if let Some(detail) = detail {
      *self.last_error.borrow_mut() = Some(detail.to_owned());
    }
    if self.syncing.get() != 0 {
      self.phase("同步中");
      return;
    }
    self.set(
      if success {
        desktop::OverlayState::Success
      } else {
        desktop::OverlayState::Failure
      },
      text,
    );
    self.restore_after(if success { 3 } else { 5 });
  }

  fn changed(&self) {
    if self.syncing.get() == 0 {
      self.set(desktop::OverlayState::Changed, "有新改动");
      self.restore_after(3);
    }
  }

  fn restore_after(&self, seconds: u64) {
    let generation = self.generation.get();
    let feedback = self.clone();
    glib::timeout_add_local_once(Duration::from_secs(seconds), move || {
      if generation == feedback.generation.get() {
        feedback.set(desktop::OverlayState::Idle, "Ngwriter");
      }
    });
  }
}

struct EditorState {
  preferences: Rc<preferences::Preferences>,
  manager: RefCell<std::rc::Weak<management::ManagementPanel>>,
  converting: Cell<bool>,
  overlay: OverlayFeedback,
  workspace: RefCell<workspace::Workspace>,
  data_dir: PathBuf,
  project_dir: Option<PathBuf>,
  project_config: Option<project_config::ProjectConfig>,
  editor: RefCell<Option<TextView>>,
  save_button: RefCell<Option<Button>>,
  attachments_directory: RefCell<Option<PathBuf>>,
  attachments: RefCell<Vec<workspace::Attachment>>,
  existing_materials: RefCell<Vec<workspace::Attachment>>,
  document_id: Rc<Cell<u64>>,
  writer_frontmatter: RefCell<Option<std::collections::BTreeMap<String, serde_yaml::Value>>>,
  writer_info_rows: RefCell<std::collections::BTreeMap<&'static str, adw::EntryRow>>,
  article_info: adw::ActionRow,
  preview_button: gtk::ToggleButton,
  convert_button: gtk::MenuButton,
  updating_writer_info: Cell<bool>,
  writer_materials: RefCell<Option<gtk::ListBox>>,
  workspace_busy: Cell<bool>,
  path: RefCell<PathBuf>,
  baseline: RefCell<Option<String>>,
  timer: RefCell<Option<glib::SourceId>>,
  timer_generation: Cell<u64>,
  saving: RefCell<bool>,
  queued_completions: RefCell<Vec<Box<dyn FnOnce(bool)>>>,
  edit_version: Cell<u64>,
  shortcuts_status: RefCell<String>,
  shortcuts_detail: RefCell<String>,
}

#[derive(Clone)]
struct CapturePushUi {
  button: Button,
  action_label: &'static str,
  button_spinner: gtk::Spinner,
  button_label: Label,
  status: Label,
  details: adw::ExpanderRow,
  details_container: gtk::ListBox,
  details_text: adw::ActionRow,
  overlay: OverlayFeedback,
  last_phase: Rc<RefCell<String>>,
  busy: Rc<Cell<bool>>,
}

#[derive(Clone)]
enum CaptureField {
  Text(adw::EntryRow),
  Toggle(adw::SwitchRow),
}

impl CaptureField {
  fn text_entry(&self) -> Option<&adw::EntryRow> {
    match self {
      Self::Text(entry) => Some(entry),
      Self::Toggle(_) => None,
    }
  }
}

impl CapturePushUi {
  fn begin(&self) -> bool {
    if self.busy.replace(true) {
      return false;
    }
    self.button.set_sensitive(false);
    self.button_label.set_text("保存中");
    self.button_spinner.set_visible(true);
    self.button_spinner.start();
    self.status.set_text("保存中");
    *self.last_phase.borrow_mut() = "保存中".into();
    self.details.set_visible(false);
    self.details_container.set_visible(false);
    self.overlay.begin();
    true
  }

  fn phase(&self, text: &str) {
    *self.last_phase.borrow_mut() = text.to_owned();
    self.button_label.set_text(text);
    self.status.set_text(text);
    self.overlay.phase(text);
  }

  fn phase_if_busy(&self, text: &str) {
    if self.busy.get() {
      self.phase(text);
    }
  }

  fn failure_label(&self) -> &'static str {
    match self.last_phase.borrow().as_str() {
      "提交中" => "提交失败",
      "检查远端" => "同步失败",
      "合并中" => "合并失败",
      "推送中" => "推送失败",
      _ => "保存失败",
    }
  }

  fn finish(&self, text: &str, details: Option<&str>, success: bool) {
    self.busy.set(false);
    self.button.set_sensitive(true);
    self.button_label.set_text(self.action_label);
    self.button_spinner.stop();
    self.button_spinner.set_visible(false);
    self.status.set_text(text);
    if let Some(details) = details {
      self.details_text.set_subtitle(details);
      self.details.set_visible(true);
      self.details_container.set_visible(true);
      self.details.set_expanded(true);
    } else {
      self.details.set_visible(false);
      self.details_container.set_visible(false);
      self.details.set_expanded(false);
    }

    self.overlay.finish(text, success, details);
  }
}

#[derive(Clone, Default)]
struct LaunchOptions {
  data_dir: Option<PathBuf>,
  project_dir: Option<PathBuf>,
}

fn main() -> glib::ExitCode {
  if matches!(std::env::args_os().nth(1).as_deref(), Some(arg) if arg == "--version" || arg == "-V")
  {
    println!("Ngwriter {}", env!("CARGO_PKG_VERSION"));
    return glib::ExitCode::SUCCESS;
  }
  if let Err(error) = adw::init() {
    eprintln!("无法初始化 Libadwaita：{error}");
    return glib::ExitCode::FAILURE;
  }
  let app = Application::builder()
    .application_id("org.ngwriter.Ngwriter")
    .flags(gtk::gio::ApplicationFlags::HANDLES_COMMAND_LINE)
    .build();
  let main_window = Rc::new(RefCell::new(None::<adw::ApplicationWindow>));
  let launch_options = Rc::new(RefCell::new(LaunchOptions::default()));
  let active_window = Rc::clone(&main_window);
  let activate_options = Rc::clone(&launch_options);
  app.connect_activate(move |app| {
    if let Some(window) = active_window.borrow().as_ref() {
      window.present();
    } else {
      *active_window.borrow_mut() = Some(build_window(app, activate_options.borrow().clone()));
    }
  });
  let command_options = Rc::clone(&launch_options);
  app.connect_command_line(move |app, command_line| {
    let arguments = command_line.arguments();
    match parse_launch_options(arguments.into_iter().skip(1)) {
      Ok(options) => {
        *command_options.borrow_mut() = options;
        app.activate();
        0.into()
      }
      Err(error) => {
        eprintln!("{error}");
        2.into()
      }
    }
  });
  app.run()
}

fn parse_launch_options(args: impl IntoIterator<Item = OsString>) -> Result<LaunchOptions, String> {
  let mut options = LaunchOptions::default();
  let mut args = args.into_iter();
  while let Some(arg) = args.next() {
    let text = arg.to_str();
    if text == Some("--data-dir") {
      options.data_dir = Some(PathBuf::from(
        args.next().ok_or("--data-dir requires a path")?,
      ));
    } else if text == Some("--project") {
      options.project_dir = Some(PathBuf::from(
        args.next().ok_or("--project requires a path")?,
      ));
    } else if let Some(value) = text.and_then(|value| value.strip_prefix("--data-dir=")) {
      options.data_dir = Some(PathBuf::from(value));
    } else if let Some(value) = text.and_then(|value| value.strip_prefix("--project=")) {
      options.project_dir = Some(PathBuf::from(value));
    } else if !arg.to_string_lossy().starts_with('-') && options.data_dir.is_none() {
      options.data_dir = Some(PathBuf::from(arg));
    } else {
      return Err(format!(
        "unknown option or unexpected argument {:?}; usage: ngwriter [--project PATH] [--data-dir PATH]",
        arg
      ));
    }
  }
  Ok(options)
}

#[cfg(test)]
mod launch_option_tests {
  use super::parse_launch_options;
  use std::ffi::OsString;
  use std::path::PathBuf;

  #[test]
  fn parses_project_and_data_directory_options() {
    let options = parse_launch_options([
      OsString::from("--project"),
      OsString::from("/tmp/site"),
      OsString::from("--data-dir=/tmp/ngwriter-data"),
    ])
    .unwrap();
    assert_eq!(options.project_dir, Some(PathBuf::from("/tmp/site")));
    assert_eq!(options.data_dir, Some(PathBuf::from("/tmp/ngwriter-data")));
  }

  #[test]
  fn rejects_unknown_options_and_missing_values() {
    assert!(parse_launch_options([OsString::from("--unknown")]).is_err());
    assert!(parse_launch_options([OsString::from("--project")]).is_err());
  }
}

fn build_window(app: &Application, options: LaunchOptions) -> adw::ApplicationWindow {
  let data_dir = options
    .data_dir
    .unwrap_or_else(|| glib::user_data_dir().join("ngwriter"));
  let project_dir = options.project_dir;
  let project_config =
    project_dir
      .as_deref()
      .and_then(|root| match project_config::ProjectConfig::load(root) {
        Ok(config) => Some(config),
        Err(error) => {
          eprintln!("Ngwriter 项目配置不可用：{error}");
          None
        }
      });
  let workspace_project_dir = project_dir.clone().filter(|_| project_config.is_some());
  let state_data_dir = data_dir.clone();
  let state = Rc::new(EditorState {
    preferences: preferences::Preferences::load(&data_dir),
    manager: RefCell::new(std::rc::Weak::new()),
    converting: Cell::new(false),
    overlay: OverlayFeedback::default(),
    workspace: RefCell::new(workspace::Workspace::at(data_dir, workspace_project_dir)),
    data_dir: state_data_dir,
    project_dir,
    project_config,
    editor: RefCell::new(None),
    save_button: RefCell::new(None),
    attachments_directory: RefCell::new(None),
    attachments: RefCell::new(Vec::new()),
    existing_materials: RefCell::new(Vec::new()),
    document_id: Rc::new(Cell::new(0)),
    writer_frontmatter: RefCell::new(None),
    writer_info_rows: RefCell::new(Default::default()),
    article_info: plain_action_row(),
    preview_button: gtk::ToggleButton::with_label("预览"),
    convert_button: gtk::MenuButton::new(),
    updating_writer_info: Cell::new(false),
    writer_materials: RefCell::new(None),
    workspace_busy: Cell::new(false),
    path: RefCell::new(storage::new_path()),
    baseline: RefCell::new(None),
    timer: RefCell::new(None),
    timer_generation: Cell::new(0),
    saving: RefCell::new(false),
    queued_completions: RefCell::new(Vec::new()),
    edit_version: Cell::new(0),
    shortcuts_status: RefCell::new("正在向桌面注册全局快捷键…".into()),
    shortcuts_detail: RefCell::new(String::new()),
  });

  let window = adw::ApplicationWindow::builder()
    .application(app)
    .title("Ngwriter")
    .default_width(900)
    .default_height(680)
    .hide_on_close(true)
    .build();
  let layout = gtk::Box::new(Orientation::Vertical, 0);
  let toolbar = adw::HeaderBar::new();
  let status = Label::new(Some(if state.project_config.is_some() {
    "选择内容类型"
  } else {
    "新条目"
  }));
  if state.project_dir.is_some() && state.project_config.is_none() {
    status.set_text("项目配置无效");
  }
  toolbar.set_title_widget(Some(&status));
  let new_button = Button::with_label("新建");
  decorate_button(&new_button, "document-new-symbolic", "新建");
  let manage_button = Button::with_label("管理内容");
  decorate_button(&manage_button, "view-list-symbolic", "管理内容");
  let save_button = Button::with_label("保存");
  decorate_button(&save_button, "document-save-symbolic", "保存");
  *state.save_button.borrow_mut() = Some(save_button.clone());
  let git_button = Button::with_label("Git 项目");
  decorate_button(&git_button, "folder-symbolic", "Git 项目");
  let settings_button = Button::with_label("设置");
  decorate_button(&settings_button, "preferences-system-symbolic", "设置");
  toolbar.pack_start(&new_button);
  toolbar.pack_end(&save_button);
  let more_button = gtk::MenuButton::new();
  more_button.set_icon_name("open-menu-symbolic");
  more_button.set_tooltip_text(Some("更多操作"));
  let more_menu = gtk::Box::new(Orientation::Vertical, 4);
  let more_popover = gtk::Popover::new();
  for action in [&manage_button, &git_button, &settings_button] {
    more_menu.append(action);
    let popover = more_popover.clone();
    action.connect_clicked(move |_| popover.popdown());
  }
  more_popover.set_child(Some(&more_menu));
  more_button.set_popover(Some(&more_popover));
  toolbar.pack_end(&more_button);

  let editor = TextView::new();
  editor.set_monospace(true);
  editor.set_wrap_mode(gtk::WrapMode::WordChar);
  editor.set_top_margin(18);
  editor.set_bottom_margin(18);
  editor.set_left_margin(20);
  editor.set_right_margin(20);
  *state.editor.borrow_mut() = Some(editor.clone());
  let image_state = Rc::clone(&state);
  let image_buffer = editor.buffer();
  let image_status = status.clone();
  materials::connect(
    &editor,
    &status,
    Rc::clone(&state.document_id),
    false,
    move |item| {
      if image_state.converting.get() {
        return false;
      }
      let Some(directory) = image_state.attachments_directory.borrow().clone() else {
        image_status.set_text("请先创建或打开项目文档");
        return false;
      };
      let link = materials::insert(
        &image_buffer,
        &image_state.path.borrow(),
        &directory,
        item,
        &image_state.existing_materials.borrow(),
        &mut image_state.attachments.borrow_mut(),
      );
      let Some(link) = link else { return false };
      materials::insert_link(&image_buffer, &link);
      refresh_writer_materials(&image_state);
      save_document(&image_state, &image_buffer, &image_status, |_| {});
      true
    },
  );
  let scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(&editor)
    .build();
  let split_view = gtk::Paned::new(Orientation::Horizontal);
  split_view.set_start_child(Some(&scroll));
  split_view.set_resize_start_child(true);
  split_view.set_shrink_start_child(false);
  split_view.set_resize_end_child(true);
  split_view.set_shrink_end_child(false);
  layout.append(&toolbar);
  let writer_sidebar = gtk::Box::new(Orientation::Vertical, 12);
  writer_sidebar.set_margin_top(12);
  writer_sidebar.set_margin_bottom(12);
  writer_sidebar.set_margin_start(12);
  writer_sidebar.set_margin_end(12);
  writer_sidebar.set_size_request(250, -1);

  let writer_info = adw::PreferencesGroup::new();
  writer_info.set_title("信息");
  let writer_info_rows = [("title", "标题"), ("date", "日期"), ("location", "位置")]
    .into_iter()
    .map(|(name, title)| {
      let row = adw::EntryRow::builder().use_markup(false).build();
      row.set_title(title);
      writer_info.add(&row);
      (name, row)
    })
    .collect::<std::collections::BTreeMap<_, _>>();
  let writer_info_actions = gtk::Box::new(Orientation::Horizontal, 6);
  *state.writer_info_rows.borrow_mut() = writer_info_rows.clone();
  let article_info = &state.article_info;
  article_info.set_title("分类与发布");
  article_info.set_activatable(true);
  article_info.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
  article_info.set_visible(false);
  writer_info.add(article_info);
  writer_info_actions.add_css_class("linked");
  writer_info_actions.set_homogeneous(true);
  writer_info_actions.set_spacing(0);
  let writer_yaml_button = Button::with_label("编辑 YAML");
  let writer_reset_button = Button::with_label("重置");
  writer_info_actions.append(&writer_yaml_button);
  writer_info_actions.append(&writer_reset_button);
  writer_info.add(&writer_info_actions);

  let writer_materials_group = adw::PreferencesGroup::new();
  writer_materials_group.set_title("材料");
  let writer_materials = gtk::ListBox::new();
  writer_materials.set_selection_mode(gtk::SelectionMode::None);
  writer_materials.add_css_class("boxed-list");
  let writer_no_materials = Label::new(Some("暂无材料"));
  writer_no_materials.add_css_class("dim-label");
  writer_materials.append(&writer_no_materials);
  writer_materials_group.add(&writer_materials);
  *state.writer_materials.borrow_mut() = Some(writer_materials.clone());

  let writer_operations = adw::PreferencesGroup::new();
  writer_operations.set_title("操作");
  let writer_operation_box = gtk::Box::new(Orientation::Vertical, 6);
  let writer_convert = state.convert_button.clone();
  writer_convert.set_sensitive(false);
  writer_convert.set_label("转换为");
  writer_convert.set_visible(state.project_config.is_some());
  let writer_convert_popover = gtk::Popover::new();
  let writer_convert_menu = gtk::Box::new(Orientation::Vertical, 4);
  writer_convert_popover.set_child(Some(&writer_convert_menu));
  writer_convert.set_popover(Some(&writer_convert_popover));
  writer_operation_box.append(&state.preview_button);
  writer_operation_box.append(&writer_convert);
  writer_operations.add(&writer_operation_box);
  writer_sidebar.append(&writer_info);
  writer_sidebar.append(&writer_materials_group);
  writer_sidebar.append(&writer_operations);

  let writer_columns = gtk::Paned::new(Orientation::Horizontal);
  let writer_narrow_preview = preview::WebPreview::new();
  let writer_narrow_preview_scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(writer_narrow_preview.widget())
    .build();
  let writer_canvas_stack = gtk::Stack::new();
  writer_canvas_stack.set_hexpand(true);
  writer_canvas_stack.set_vexpand(true);
  writer_canvas_stack.add_named(&split_view, Some("editor"));
  writer_canvas_stack.add_named(&writer_narrow_preview_scroll, Some("preview"));
  writer_canvas_stack.set_visible_child_name("editor");
  let writer_sidebar_scroll = ScrolledWindow::builder()
    .hexpand(false)
    .vexpand(true)
    .min_content_width(270)
    .child(&writer_sidebar)
    .build();
  writer_columns.set_start_child(Some(&writer_sidebar_scroll));
  writer_columns.set_end_child(Some(&writer_canvas_stack));
  writer_columns.set_position(270);
  writer_columns.set_resize_start_child(false);
  writer_columns.set_shrink_start_child(false);
  writer_columns.set_resize_end_child(true);
  writer_columns.set_shrink_end_child(false);
  let writer_body = gtk::Box::new(Orientation::Vertical, 0);
  writer_body.append(&writer_columns);
  layout.append(&writer_body);
  window.set_content(Some(&layout));
  let buffer = editor.buffer();

  article_info.connect_activated({
    let parent = window.clone();
    let state = Rc::downgrade(&state);
    let buffer = buffer.clone();
    let status = status.clone();
    move |_| {
      if let Some(state) = state.upgrade() {
        article_info::show(&parent, &state, &buffer, &status);
      }
    }
  });

  writer_reset_button.connect_clicked({
    let buffer = buffer.clone();
    let status = status.clone();
    let config = state.project_config.clone();
    let reset_state = Rc::clone(&state);
    move |_| {
      let frontmatter = reset_state.writer_frontmatter.borrow().clone();
      if let Some(frontmatter) = frontmatter {
        let regenerated = config.as_ref().and_then(|config| {
          let path = reset_state.path.borrow();
          config.collections.keys().find_map(|collection| {
            config
              .create_document(collection, &frontmatter)
              .ok()
              .filter(|document| document.path == *path)
              .map(|document| document.frontmatter)
          })
        });
        if let Some(fields) = regenerated {
          *reset_state.writer_frontmatter.borrow_mut() = Some(fields);
          reset_state
            .edit_version
            .set(reset_state.edit_version.get().wrapping_add(1));
          refresh_writer_info(&reset_state);
          status.set_text("已重置文档信息");
          save_document(&reset_state, &buffer, &status, |_| {});
        } else {
          status.set_text("无法根据项目规则重置文档信息");
        }
      } else {
        status.set_text("当前文档没有可重置的信息");
      }
    }
  });
  writer_yaml_button.connect_clicked({
    let parent = window.clone();
    let state = Rc::clone(&state);
    let buffer = buffer.clone();
    let status = status.clone();
    move |_| show_writer_yaml_editor(&parent, &state, &buffer, &status)
  });

  let capture_window = adw::ApplicationWindow::builder()
    .application(app)
    .title("速记")
    .default_width(700)
    .default_height(600)
    .width_request(320)
    .height_request(360)
    .hide_on_close(true)
    .build();
  let capture_view = TextView::new();
  capture_view.set_wrap_mode(gtk::WrapMode::WordChar);
  capture_view.set_bottom_margin(24);
  capture_view.set_left_margin(24);
  capture_view.set_right_margin(24);
  capture_view.update_property(&[gtk::accessible::Property::Label("速记正文")]);
  let capture_scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(&capture_view)
    .build();
  let capture_body = gtk::Overlay::new();
  capture_body.set_child(Some(&capture_scroll));
  let capture_body_hint = Label::new(Some("写下内容…"));
  capture_body_hint.set_halign(gtk::Align::Start);
  capture_body_hint.set_valign(gtk::Align::Start);
  capture_body_hint.set_margin_start(24);
  capture_body_hint.set_can_target(false);
  capture_body_hint.add_css_class("dim-label");
  capture_body.add_overlay(&capture_body_hint);
  let capture_header = adw::HeaderBar::new();
  capture_header.set_show_start_title_buttons(false);
  capture_header.set_show_end_title_buttons(false);
  let capture_collection = state
    .project_config
    .as_ref()
    .map(|config| collection_label(&config.capture.default_collection))
    .unwrap_or_default();
  capture_header.set_title_widget(Some(&adw::WindowTitle::new("速记", capture_collection)));
  let capture_metadata = adw::PreferencesGroup::new();
  capture_metadata
    .upcast_ref::<gtk::Widget>()
    .update_property(&[gtk::accessible::Property::Label("信息")]);
  let capture_entries = Rc::new(RefCell::new(std::collections::BTreeMap::<
    String,
    CaptureField,
  >::new()));
  let capture_can_push = !capture_collection.is_empty();
  if let Some(config) = state.project_config.as_ref() {
    if let Some(rule) = config.collections.get(&config.capture.default_collection) {
      let mut names = vec!["title".to_owned(), "date".to_owned(), "location".to_owned()];
      for field in rule
        .create
        .required_fields
        .iter()
        .chain(rule.create.optional_fields.iter())
        .chain(rule.create.defaults.keys())
      {
        if !names.contains(field) {
          names.push(field.clone());
        }
      }
      let extra = adw::ExpanderRow::new();
      extra.set_title("更多信息");
      let mut has_extra = false;
      for field in names {
        let initial = rule.create.defaults.get(&field);
        let metadata_field = if matches!(field.as_str(), "draft" | "pinned" | "hidden")
          || matches!(initial, Some(serde_yaml::Value::Bool(_)))
        {
          let row = adw::SwitchRow::builder().use_markup(false).build();
          row.set_title(&metadata_field_label(
            &field,
            rule.create.required_fields.contains(&field),
          ));
          CaptureField::Toggle(row)
        } else {
          let row = adw::EntryRow::builder().use_markup(false).build();
          row.set_title(&metadata_field_label(
            &field,
            rule.create.required_fields.contains(&field),
          ));
          match field.as_str() {
            "title" => row.set_tooltip_text(Some("默认取正文首句")),
            "date" => row.set_tooltip_text(Some("默认当天")),
            _ => {}
          }
          CaptureField::Text(row)
        };
        if matches!(field.as_str(), "title" | "date" | "location")
          || rule.create.required_fields.contains(&field)
        {
          add_capture_field_to_group(&capture_metadata, &metadata_field);
        } else {
          add_capture_field_to_expander(&extra, &metadata_field);
          has_extra = true;
        }
        capture_entries.borrow_mut().insert(field, metadata_field);
      }
      if has_extra {
        capture_metadata.add(&extra);
      }
    }
  }
  capture_metadata.set_visible(capture_can_push);

  let capture_actions = gtk::Box::new(Orientation::Vertical, 6);
  let capture_new_button = Button::with_label("新建");
  let capture_previous_button = Button::with_label("上一篇");
  let capture_preview_button = Button::with_label("预览");
  let capture_convert_button = Button::with_label("转换为文章");
  capture_convert_button.set_visible(state.project_config.is_some());
  let capture_navigation = gtk::Box::new(Orientation::Horizontal, 0);
  capture_navigation.add_css_class("linked");
  capture_navigation.set_homogeneous(true);
  capture_navigation.append(&capture_new_button);
  capture_navigation.append(&capture_previous_button);
  capture_actions.append(&capture_navigation);
  let capture_tools = gtk::Box::new(Orientation::Horizontal, 6);
  capture_tools.set_homogeneous(true);
  capture_tools.append(&capture_preview_button);
  capture_tools.append(&capture_convert_button);
  capture_actions.append(&capture_tools);

  let capture_status = Label::new(None);
  capture_status.set_wrap(true);
  capture_status.set_wrap_mode(gtk::pango::WrapMode::WordChar);
  capture_status.set_justify(gtk::Justification::Center);
  capture_status.set_lines(2);
  capture_status.set_ellipsize(gtk::pango::EllipsizeMode::End);
  capture_status.add_css_class("caption");
  capture_status.add_css_class("dim-label");
  let capture_push = Button::new();
  capture_push.add_css_class("suggested-action");
  capture_push.add_css_class("pill");
  capture_push.set_visible(capture_can_push);
  capture_push.set_sensitive(capture_can_push);
  let capture_push_content = gtk::Box::new(Orientation::Horizontal, 8);
  capture_push_content.set_halign(gtk::Align::Center);
  let capture_push_spinner = gtk::Spinner::new();
  capture_push_spinner.set_visible(false);
  let capture_action_label = if state
    .project_config
    .as_ref()
    .is_some_and(|config| config.git.on_explicit_save == project_config::SyncPolicy::CommitOnly)
  {
    "保存并提交"
  } else {
    "保存并推送"
  };
  capture_push.set_tooltip_text(Some(&format!("{capture_action_label} (Ctrl+S)")));
  capture_new_button.set_tooltip_text(Some("新建速记 (Ctrl+N)"));
  let capture_push_label = Label::new(Some(capture_action_label));
  capture_push_content.append(&capture_push_spinner);
  capture_push_content.append(&capture_push_label);
  capture_push.set_child(Some(&capture_push_content));

  let capture_yaml_button = Button::with_label("编辑 YAML");
  capture_yaml_button.set_tooltip_text(Some("编辑文档信息"));
  let capture_reset_button = Button::with_label("重置");
  let capture_info_buttons = gtk::Box::new(Orientation::Horizontal, 0);
  capture_info_buttons.add_css_class("linked");
  capture_info_buttons.set_homogeneous(true);
  capture_info_buttons.append(&capture_yaml_button);
  capture_info_buttons.append(&capture_reset_button);
  // A header suffix competes with the heading for the narrow sidebar.
  // Give the linked actions the row and keep the group name accessible.
  capture_info_buttons.set_visible(capture_can_push);

  let capture_materials = adw::PreferencesGroup::new();
  capture_materials.set_title("材料");
  capture_materials.set_visible(capture_can_push);
  let capture_material_grid = gtk::Grid::new();
  capture_material_grid.set_column_spacing(12);
  capture_material_grid.set_row_spacing(8);
  refresh_capture_materials(&capture_material_grid, &[]);
  capture_materials.add(&capture_material_grid);
  let capture_attachments: Rc<RefCell<Vec<workspace::Attachment>>> =
    Rc::new(RefCell::new(Vec::new()));

  let capture_sidebar = gtk::Box::new(Orientation::Vertical, 18);
  capture_sidebar.set_margin_start(16);
  capture_sidebar.set_margin_end(16);
  capture_sidebar.set_margin_top(6);
  capture_sidebar.set_margin_bottom(12);
  capture_sidebar.append(&capture_info_buttons);
  capture_sidebar.append(&capture_metadata);
  capture_sidebar.append(&capture_materials);
  capture_sidebar.append(&capture_actions);

  let capture_preview = preview::WebPreview::new();
  let capture_preview_scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(capture_preview.widget())
    .build();
  let capture_stack = gtk::Stack::new();
  capture_stack.set_hexpand(true);
  capture_stack.set_vexpand(true);
  capture_stack.add_named(&capture_body, Some("edit"));
  capture_stack.add_named(&capture_preview_scroll, Some("preview"));
  capture_stack.set_visible_child_name("edit");
  let capture_main = gtk::Box::new(Orientation::Vertical, 0);
  // Keep the drag strip outside both the text selection and the preview.
  let capture_handle = gtk::WindowHandle::new();
  capture_handle.set_height_request(48);
  capture_handle.add_css_class("view");
  let sidebar_toggle = Button::from_icon_name("sidebar-show-symbolic");
  sidebar_toggle.set_tooltip_text(Some("显示侧栏 (F9)"));
  sidebar_toggle.set_halign(gtk::Align::Start);
  sidebar_toggle.set_valign(gtk::Align::Center);
  sidebar_toggle.set_margin_start(8);
  sidebar_toggle.add_css_class("flat");
  sidebar_toggle.set_visible(false);
  capture_handle.set_child(Some(&sidebar_toggle));
  capture_main.append(&capture_handle);
  capture_main.append(&capture_stack);

  let capture_error = adw::ExpanderRow::new();
  capture_error.set_title("查看错误");
  capture_error.set_visible(false);
  let capture_error_list = gtk::ListBox::new();
  capture_error_list.set_selection_mode(gtk::SelectionMode::None);
  capture_error_list.add_css_class("boxed-list");
  capture_error_list.set_visible(false);
  let capture_error_text = plain_action_row();
  capture_error_text.set_title("原因");
  capture_error_text.set_subtitle_lines(0);
  capture_error_text.set_subtitle_selectable(true);
  capture_error.add_row(&capture_error_text);
  capture_error_list.append(&capture_error);
  let capture_error_scroll = ScrolledWindow::builder()
    .hscrollbar_policy(gtk::PolicyType::Never)
    .propagate_natural_height(true)
    .max_content_height(128)
    .child(&capture_error_list)
    .build();
  capture_error_list
    .bind_property("visible", &capture_error_scroll, "visible")
    .sync_create()
    .build();
  let capture_footer = gtk::Box::new(Orientation::Vertical, 6);
  capture_footer.set_margin_start(16);
  capture_footer.set_margin_end(16);
  capture_footer.set_margin_top(6);
  capture_footer.set_margin_bottom(12);
  capture_footer.append(&capture_error_scroll);
  capture_footer.append(&capture_status);
  capture_footer.append(&capture_push);
  let capture_sidebar_scroll = ScrolledWindow::builder()
    .hscrollbar_policy(gtk::PolicyType::Never)
    .vexpand(true)
    .child(&capture_sidebar)
    .build();
  let capture_toolbar = adw::ToolbarView::new();
  capture_toolbar.add_top_bar(&capture_header);
  capture_toolbar.set_content(Some(&capture_sidebar_scroll));
  capture_toolbar.add_bottom_bar(&capture_footer);
  let capture_columns = adw::OverlaySplitView::builder()
    .sidebar(&capture_toolbar)
    .min_sidebar_width(264.0)
    .max_sidebar_width(320.0)
    .sidebar_width_fraction(0.39)
    .content(&capture_main)
    .build();
  capture_window.set_content(Some(&capture_columns));
  let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
    adw::BreakpointConditionLengthType::MaxWidth,
    580.0,
    adw::LengthUnit::Sp,
  ));
  breakpoint.add_setter(&capture_columns, "collapsed", Some(&true.to_value()));
  breakpoint.add_setter(&sidebar_toggle, "visible", Some(&true.to_value()));
  capture_window.add_breakpoint(breakpoint);
  let columns = capture_columns.downgrade();
  sidebar_toggle.connect_clicked(move |_| {
    if let Some(columns) = columns.upgrade() {
      columns.set_show_sidebar(true);
    }
  });
  gtk::prelude::GtkWindowExt::set_focus(&capture_window, Some(&capture_view));
  let capture = Rc::new(capture::Capture {
    state: Rc::clone(&state),
    window: capture_window.clone(),
    columns: capture_columns,
    view: capture_view,
    hint: capture_body_hint,
    entries: capture_entries,
    raw: RefCell::new(Default::default()),
    grid: capture_material_grid,
    materials: RefCell::new(Vec::new()),
    pending: capture_attachments,
    stack: capture_stack,
    preview: capture_preview,
    preview_button: capture_preview_button,
    new_button: capture_new_button,
    previous_button: capture_previous_button,
    convert_button: capture_convert_button,
    yaml_button: capture_yaml_button,
    reset_button: capture_reset_button,
    feedback: CapturePushUi {
      button: capture_push,
      action_label: capture_action_label,
      button_spinner: capture_push_spinner,
      button_label: capture_push_label,
      status: capture_status,
      details: capture_error,
      details_container: capture_error_list,
      details_text: capture_error_text,
      overlay: state.overlay.clone(),
      last_phase: Rc::new(RefCell::new("保存中".into())),
      busy: Rc::new(Cell::new(false)),
    },
    session: Default::default(),
  });
  let writer = ManagedWriter {
    state: Rc::clone(&state),
    window: window.clone(),
    status: status.clone(),
    buffer: buffer.clone(),
    capture: Rc::clone(&capture),
  };
  capture.connect(&writer);
  conversion::connect(&writer, &writer_convert_menu, &writer_convert_popover);
  state.preferences.bind_editors(&editor, &capture.view);

  let overlay = ApplicationWindow::builder()
    .application(app)
    .title("Ngwriter 速记")
    .decorated(false)
    .build();
  overlay.set_focusable(false);
  let overlay_window = capture_window.clone();
  let overlay_button = desktop::overlay_button("✎", move || {
    if overlay_window.is_visible() {
      overlay_window.set_visible(false);
    } else {
      overlay_window.present();
    }
  });
  *state.overlay.button.borrow_mut() = Some(overlay_button.clone());
  overlay.set_child(Some(&overlay_button));
  let overlay_menu = gtk::Popover::new();
  let menu_items = gtk::Box::new(Orientation::Vertical, 6);
  let reopen_main = Button::with_label("打开主窗口");
  let reopen_capture = Button::with_label("打开速记窗口");
  let open_manage = Button::with_label("管理内容");
  let open_settings = Button::with_label("设置");
  menu_items.append(&reopen_main);
  menu_items.append(&reopen_capture);
  menu_items.append(&open_manage);
  menu_items.append(&open_settings);
  overlay_menu.set_child(Some(&menu_items));
  overlay_menu.set_parent(&overlay_button);
  let main_to_reopen = window.clone();
  let menu_to_close = overlay_menu.clone();
  reopen_main.connect_clicked(move |_| {
    main_to_reopen.present();
    menu_to_close.popdown();
  });
  let capture_to_reopen = capture_window.clone();
  let menu_to_close = overlay_menu.clone();
  reopen_capture.connect_clicked(move |_| {
    capture_to_reopen.present();
    menu_to_close.popdown();
  });
  let manage_to_open = manage_button.clone();
  let menu_to_close = overlay_menu.clone();
  open_manage.connect_clicked(move |_| {
    manage_to_open.emit_clicked();
    menu_to_close.popdown();
  });
  let settings_to_open = settings_button.clone();
  let menu_to_close = overlay_menu.clone();
  open_settings.connect_clicked(move |_| {
    settings_to_open.emit_clicked();
    menu_to_close.popdown();
  });
  if let Some(config) = state.project_config.clone() {
    for (collection, _) in &config.collections {
      let create = Button::with_label(&format!("新建{}", collection_label(collection)));
      let parent = window.clone();
      let config = config.clone();
      let collection = collection.clone();
      let create_state = Rc::clone(&state);
      let create_buffer = buffer.clone();
      let create_status = status.clone();
      let menu = overlay_menu.clone();
      create.connect_clicked(move |_| {
        menu.popdown();
        if create_state.converting.get() {
          return;
        }
        let parent = parent.clone();
        let config = config.clone();
        let collection = collection.clone();
        let state = Rc::clone(&create_state);
        let buffer = create_buffer.clone();
        let status = create_status.clone();
        parent.present();
        if !writer_has_document(&state) {
          let body = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string();
          show_document_form(
            &parent,
            &config,
            &collection,
            &state,
            &buffer,
            &status,
            body,
          );
          return;
        }
        save_document(
          &create_state,
          &create_buffer,
          &create_status,
          move |saved| {
            if saved {
              show_document_form(
                &parent,
                &config,
                &collection,
                &state,
                &buffer,
                &status,
                String::new(),
              );
            }
          },
        );
      });
      menu_items.append(&create);
    }
  }
  let context_click = gtk::GestureClick::new();
  context_click.set_button(3);
  let menu_to_open = overlay_menu.clone();
  let overlay_button_for_menu = overlay_button.clone();
  context_click.connect_pressed(move |_, _, _, _| {
    menu_to_open.set_position(desktop::menu_side(&overlay_button_for_menu));
    menu_to_open.popup();
  });
  overlay_button.add_controller(context_click);
  if desktop::configure_overlay(&overlay) {
    state.preferences.bind_overlay(&overlay);
  } else {
    overlay.close();
  }

  let editor_window_for_overlay = window.clone();
  let overlay_key = gtk::EventControllerKey::new();
  overlay_key.connect_key_pressed(move |_, key, _, _| {
    if key == gtk::gdk::Key::Escape {
      editor_window_for_overlay.set_visible(false);
      return glib::Propagation::Stop;
    }
    glib::Propagation::Proceed
  });
  overlay.add_controller(overlay_key);

  let preview_state = Rc::new(RefCell::new(None::<(preview::WebPreview, ScrolledWindow)>));
  let preview_split = split_view.clone();
  let preview_buffer = buffer.clone();
  let preview_status = status.clone();
  let preview_toggle_state = Rc::clone(&preview_state);
  let preview_document = Rc::clone(&state);
  let preview_window_width = window.clone();
  let preview_canvas_stack = writer_canvas_stack.clone();
  let preview_narrow = writer_narrow_preview;
  state.preview_button.connect_toggled(move |button| {
    if !button.is_active() {
      preview_split.set_end_child(None::<&gtk::Widget>);
      preview_canvas_stack.set_visible_child_name("editor");
      button.set_label("预览");
      return;
    }
    if preview_toggle_state.borrow().is_none() {
      let preview = preview::WebPreview::new();
      let scroll = ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(preview.widget())
        .build();
      *preview_toggle_state.borrow_mut() = Some((preview, scroll));
    }
    if let Some((preview, scroll)) = preview_toggle_state.borrow().as_ref() {
      let body = preview_buffer.text(
        &preview_buffer.start_iter(),
        &preview_buffer.end_iter(),
        true,
      );
      let text = body.to_string();
      if preview_window_width.width() < 1000 {
        if let Err(error) = render_writer(&preview_document, &preview_narrow, &text) {
          preview_status.set_text(&format!("预览失败：{error}"));
          button.set_active(false);
          return;
        }
        preview_canvas_stack.set_visible_child_name("preview");
      } else {
        if let Err(error) = render_writer(&preview_document, preview, &text) {
          preview_status.set_text(&format!("预览失败：{error}"));
          button.set_active(false);
          return;
        }
        preview_canvas_stack.set_visible_child_name("editor");
        preview_split.set_end_child(Some(scroll));
        preview_split.set_position((preview_window_width.width().max(900) / 2) as i32);
      }
      button.set_label("隐藏预览");
    }
  });

  let changed_state = Rc::clone(&state);
  let changed_status = status.clone();
  let changed_buffer = buffer.clone();
  let changed_preview = Rc::clone(&preview_state);
  let schedule_save = Rc::new(move || {
    if changed_state.updating_writer_info.get() {
      return;
    }
    changed_state
      .edit_version
      .set(changed_state.edit_version.get().wrapping_add(1));
    changed_status.set_text("有未保存更改");
    changed_state.overlay.changed();
    cancel_writer_timer(&changed_state);
    let timer_generation = changed_state.timer_generation.get();
    let state = Rc::clone(&changed_state);
    let status = changed_status.clone();
    let buffer = changed_buffer.clone();
    let preview = Rc::clone(&changed_preview);
    *changed_state.timer.borrow_mut() = Some(glib::timeout_add_local_once(
      changed_state.preferences.autosave_delay(),
      move || {
        if state.timer_generation.get() != timer_generation {
          return;
        }
        state.timer.borrow_mut().take();
        save_document(&state, &buffer, &status, |_| {});
        if state.preview_button.is_active()
          && let Some((preview, scroll)) = preview.borrow().as_ref()
          && scroll.parent().is_some()
        {
          let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
          if let Err(error) = render_writer(&state, preview, &text) {
            status.set_text(&format!("预览失败：{error}"));
          }
        }
      },
    ));
  });
  let body_changed = Rc::clone(&schedule_save);
  buffer.connect_changed(move |_| body_changed());

  for (name, row) in &writer_info_rows {
    let state = Rc::clone(&state);
    let name = (*name).to_owned();
    let schedule_save = Rc::clone(&schedule_save);
    row.connect_changed(move |row| {
      if state.updating_writer_info.get() || !writer_has_document(&state) {
        return;
      }
      if state.writer_frontmatter.borrow().is_none()
        && (state.project_config.is_none() || !state.article_info.is_sensitive())
      {
        return;
      }
      let mut fields = state
        .writer_frontmatter
        .borrow()
        .clone()
        .unwrap_or_default();
      let value = row.text();
      if value.trim().is_empty() {
        fields.remove(&name);
      } else {
        fields.insert(name.clone(), form_field_value(&name, &value));
      }
      *state.writer_frontmatter.borrow_mut() = Some(fields);
      schedule_save();
    });
  }

  let save_state = Rc::clone(&state);
  let save_status = status.clone();
  let save_buffer = buffer.clone();
  let save_parent = window.clone();
  if state.project_config.is_some() {
    decorate_button(&save_button, "document-save-symbolic", capture_action_label);
  }
  save_button.connect_clicked(move |_| {
    if save_state.project_config.is_some() {
      if !writer_has_document(&save_state) {
        if let Some(config) = save_state.project_config.clone() {
          let body = save_buffer
            .text(&save_buffer.start_iter(), &save_buffer.end_iter(), true)
            .to_string();
          show_collection_chooser(
            &save_parent,
            &config,
            &save_state,
            &save_buffer,
            &save_status,
            body,
          );
        }
        return;
      }
      let push_state = Rc::clone(&save_state);
      let push_buffer = save_buffer.clone();
      let push_status = save_status.clone();
      save_document(&save_state, &save_buffer, &save_status, move |saved| {
        if saved {
          push_document(&push_state, &push_buffer, &push_status);
        }
      });
    } else {
      save_document(&save_state, &save_buffer, &save_status, |_| {});
    }
  });

  let git_app = app.clone();
  let git_state = Rc::clone(&state);
  let git_buffer = buffer.clone();
  let git_status = status.clone();
  git_button.connect_clicked(move |_| {
    show_git_panel(&git_app, &git_state, &git_buffer, &git_status);
  });

  let new_state = Rc::clone(&state);
  let new_buffer = buffer.clone();
  let new_status = status.clone();
  let new_window = window.clone();
  new_button.connect_clicked(move |_| {
    if new_state.converting.get() {
      return;
    }
    if let Some(config) = new_state.project_config.clone() {
      if !writer_has_document(&new_state) {
        let body = new_buffer
          .text(&new_buffer.start_iter(), &new_buffer.end_iter(), true)
          .to_string();
        show_collection_chooser(
          &new_window,
          &config,
          &new_state,
          &new_buffer,
          &new_status,
          body,
        );
        return;
      }
      let parent = new_window.clone();
      let state = Rc::clone(&new_state);
      let buffer = new_buffer.clone();
      let status = new_status.clone();
      save_document(&new_state, &new_buffer, &new_status, move |saved| {
        if saved {
          show_collection_chooser(&parent, &config, &state, &buffer, &status, String::new());
        }
      });
      return;
    }
    let state = Rc::clone(&new_state);
    let buffer = new_buffer.clone();
    let status = new_status.clone();
    save_document(&new_state, &new_buffer, &new_status, move |saved| {
      if saved {
        *state.path.borrow_mut() = storage::new_path();
        *state.baseline.borrow_mut() = None;
        set_writer_document(&state, &buffer, "");
        status.set_text("新条目");
      }
    });
  });

  let shortcut_capture = capture_window.clone();
  let shortcut_new = new_button.clone();
  let shortcut_manage = manage_button.clone();
  let shortcut_status = status.clone();
  let shortcut_state = Rc::clone(&state);
  glib::MainContext::default().spawn_local(async move {
    #[cfg(feature = "portal")]
    {
      use futures_util::StreamExt;
      match desktop::register_shortcuts().await {
        Ok((portal, _session)) => {
          *shortcut_state.shortcuts_status.borrow_mut() = "已向桌面注册 3 个全局快捷键".into();
          shortcut_status.set_text("快捷键已注册");
          match portal.receive_activated().await {
            Ok(mut events) => {
              while let Some(event) = events.next().await {
                match event.shortcut_id() {
                  "capture" => {
                    if shortcut_capture.is_visible() {
                      shortcut_capture.set_visible(false);
                    } else {
                      shortcut_capture.present();
                    }
                  }
                  "new-note" => shortcut_new.emit_clicked(),
                  "manage" => shortcut_manage.emit_clicked(),
                  _ => {}
                }
              }
            }
            Err(error) => {
              let message = format!("全局快捷键事件接收失败：{error}");
              *shortcut_state.shortcuts_status.borrow_mut() = "快捷键未注册".into();
              *shortcut_state.shortcuts_detail.borrow_mut() = message;
              shortcut_status.set_text("快捷键未注册");
            }
          }
        }
        Err(error) => {
          let message = error.to_string();
          *shortcut_state.shortcuts_status.borrow_mut() = "快捷键未注册".into();
          *shortcut_state.shortcuts_detail.borrow_mut() = message;
          shortcut_status.set_text("快捷键未注册");
        }
      }
    }
    #[cfg(not(feature = "portal"))]
    {
      let _ = (shortcut_new, shortcut_manage, shortcut_status);
      *shortcut_state.shortcuts_status.borrow_mut() = "快捷键未启用".into();
    }
  });

  let settings_app = app.clone();
  let settings_state = Rc::clone(&state);
  let settings = glib::WeakRef::<adw::PreferencesWindow>::new();
  settings_button.connect_clicked(move |_| {
    if let Some(existing) = settings.upgrade() {
      existing.present();
    } else {
      let window = show_settings(&settings_app, &settings_state);
      settings.set(Some(&window));
    }
  });

  let manager = glib::WeakRef::<adw::ApplicationWindow>::new();
  let manage_app = app.clone();
  let manage_writer = writer;
  manage_button.connect_clicked(move |_| {
    if let Some(existing) = manager.upgrade() {
      refresh_open_manager(&manage_writer.state);
      existing.present();
      return;
    }
    let panel_window = adw::ApplicationWindow::builder()
      .application(&manage_app)
      .title("内容管理")
      .default_width(720)
      .default_height(620)
      .build();
    manager.set(Some(&panel_window));
    let panel = management::ManagementPanel::new();
    *manage_writer.state.manager.borrow_mut() = Rc::downgrade(&panel);
    panel_window.set_content(Some(panel.widget()));
    refresh_open_manager(&manage_writer.state);

    let writer = manage_writer.clone();
    let action_panel = Rc::downgrade(&panel);
    let action_window = panel_window.downgrade();
    panel.connect_action(move |action| {
      let (Some(panel), Some(window)) = (action_panel.upgrade(), action_window.upgrade()) else {
        return;
      };
      if panel.is_busy() || writer.state.converting.get() {
        return;
      }
      let writer = writer.clone();
      panel.set_busy(true);
      window.set_deletable(false);
      writer.window.set_sensitive(false);
      glib::MainContext::default().spawn_local(async move {
        let result = writer.perform(action, &panel).await;
        writer.window.set_sensitive(true);
        window.set_deletable(true);
        panel.set_busy(false);
        match result {
          Ok(true) => {
            window.close();
            writer.window.present();
            if let Some(editor) = writer.state.editor.borrow().as_ref() {
              editor.grab_focus();
            }
          }
          Ok(false) => {}
          Err((message, detail)) => panel.show_error(message, &detail),
        }
      });
    });
    // The window owns its panel. Button handlers only retain weak references.
    panel_window.connect_close_request(move |window| {
      if panel.is_busy() && !window.is_deletable() {
        glib::Propagation::Stop
      } else {
        glib::Propagation::Proceed
      }
    });
    panel_window.present();
  });

  let close_state = Rc::clone(&state);
  let close_buffer = buffer.clone();
  let close_status = status.clone();
  let close_window = window.clone();
  window.connect_close_request(move |_| {
    if close_state.converting.get() {
      return glib::Propagation::Stop;
    }
    cancel_writer_timer(&close_state);
    if !writer_has_document(&close_state) {
      close_window.set_visible(false);
      return glib::Propagation::Stop;
    }
    let window = close_window.clone();
    save_document(&close_state, &close_buffer, &close_status, move |saved| {
      if saved {
        window.set_visible(false);
      }
    });
    glib::Propagation::Stop
  });
  window.present();
  window
}

fn refresh_open_manager(state: &Rc<EditorState>) {
  let Some(panel) = state.manager.borrow().upgrade() else {
    return;
  };
  if panel.is_busy() {
    return;
  }
  let state = Rc::clone(state);
  panel.set_busy(true);
  glib::MainContext::default().spawn_local(async move {
    refresh_management(&state, &panel).await;
    panel.set_busy(false);
  });
}

async fn refresh_management(state: &Rc<EditorState>, panel: &management::ManagementPanel) {
  let config = state.project_config.clone();
  match run_workspace(state, move |session| {
    let catalog = session.catalog()?;
    let documents = managed_documents(session, &catalog, config.as_ref());
    Ok((catalog, documents))
  })
  .await
  {
    Ok((catalog, documents)) => {
      panel.set_documents(&documents, &catalog, state.project_config.is_some())
    }
    Err(error) => panel.show_error("读取列表失败", &error),
  }
}

#[derive(Clone)]
struct ManagedWriter {
  state: Rc<EditorState>,
  window: adw::ApplicationWindow,
  status: Label,
  buffer: gtk::TextBuffer,
  capture: Rc<capture::Capture>,
}

impl ManagedWriter {
  async fn save_before_switch(&self) -> Result<(), (&'static str, String)> {
    let state = &self.state;
    if !writer_has_document(state) && !*state.saving.borrow() {
      let has_info = state.project_config.is_some()
        && state
          .writer_info_rows
          .borrow()
          .values()
          .any(|row| !row.text().trim().is_empty());
      if self.buffer.char_count() == 0 && state.attachments.borrow().is_empty() && !has_info {
        return Ok(());
      }
      if state.project_config.is_some() {
        return Err(("请先保存当前草稿", "在写作窗口选择内容类型".into()));
      }
    }
    let (sender, receiver) = futures_channel::oneshot::channel();
    save_document(state, &self.buffer, &self.status, move |saved| {
      let _ = sender.send(saved);
    });
    if receiver.await.unwrap_or(false) {
      Ok(())
    } else {
      Err(("当前文档保存失败", self.status.text().to_string()))
    }
  }

  fn select(&self, document: Option<storage::Document>) {
    let state = &self.state;
    let (path, text) = document.map_or_else(
      || (storage::new_path(), None),
      |document| (document.path, Some(document.text)),
    );
    *state.attachments_directory.borrow_mut() = state
      .project_config
      .as_ref()
      .and_then(|config| workspace::attachment_directory(config, &path, text.as_deref()?));
    *state.path.borrow_mut() = path;
    *state.baseline.borrow_mut() = text;
    state.attachments.borrow_mut().clear();
    set_writer_document(
      state,
      &self.buffer,
      state.baseline.borrow().as_deref().unwrap_or_default(),
    );
  }

  // Only opening a document or a recovery copy switches to the writer.
  async fn perform(
    &self,
    action: management::ManagementAction,
    panel: &management::ManagementPanel,
  ) -> Result<bool, (&'static str, String)> {
    use management::ManagementAction;
    let state = &self.state;
    match action {
      ManagementAction::Open(path)
        if writer_has_document(state) && path == *state.path.borrow() =>
      {
        state.preview_button.set_active(false);
        return Ok(true);
      }
      ManagementAction::Open(_) | ManagementAction::Recover(_) => {
        self.save_before_switch().await?;
        let document = run_workspace(state, move |session| match action {
          ManagementAction::Open(path) => session.load(&path),
          ManagementAction::Recover(path) => session.recover(&path),
          _ => unreachable!(),
        })
        .await
        .map_err(|detail| ("打开失败", detail))?;
        self.select(Some(document));
        self.status.set_text("已打开");
        return Ok(true);
      }
      ManagementAction::Trash(path) => {
        let in_capture = self.capture.path().as_ref() == Some(&path);
        if in_capture && self.capture.in_use() {
          return Err(("速记正在使用此文档", "关闭速记并等待保存完成".into()));
        }
        let current = path == *state.path.borrow();
        if current {
          self.save_before_switch().await?;
        }
        let expected = current.then(|| state.baseline.borrow().clone()).flatten();
        let target = path.clone();
        run_workspace(state, move |session| {
          let document = session.read(&target)?;
          if expected.is_some_and(|text| text != document.text) {
            return Err(storage::StorageError::Conflict(target));
          }
          session.trash(document)
        })
        .await
        .map_err(|detail| ("移入回收站失败", detail))?;
        if current {
          self.select(None);
          self.status.set_text("新条目");
        }
        self.capture.forget(&path);
        panel.notify(if state.project_config.is_some() {
          "已移入本地回收站，线上内容保留"
        } else {
          "已移入回收站"
        });
      }
      ManagementAction::Restore(id) => {
        let restored = run_workspace(state, move |session| session.restore(&id))
          .await
          .map_err(|detail| ("恢复失败", detail))?;
        panel.notify(&format!("已恢复到 {}", restored.path.display()));
      }
      ManagementAction::Purge(id) => {
        run_workspace(state, move |session| session.purge(&id))
          .await
          .map_err(|detail| ("删除失败", detail))?;
        panel.notify("已永久删除本地副本");
      }
    }
    refresh_management(state, panel).await;
    Ok(false)
  }
}

fn save_document(
  state: &Rc<EditorState>,
  buffer: &gtk::TextBuffer,
  status: &Label,
  on_complete: impl FnOnce(bool) + 'static,
) {
  if *state.saving.borrow() {
    status.set_text("保存队列中有更新");
    state
      .queued_completions
      .borrow_mut()
      .push(Box::new(on_complete));
    return;
  }
  let body = buffer
    .text(&buffer.start_iter(), &buffer.end_iter(), true)
    .to_string();
  let text = writer_document_text(state, &body);
  let baseline = state.baseline.borrow().clone();
  if state.project_config.is_some()
    && baseline.is_none()
    && state.writer_frontmatter.borrow().is_none()
  {
    status.set_text("先选择内容类型");
    on_complete(false);
    return;
  }
  if baseline.as_deref() == Some(text.as_str()) || baseline.is_none() && text.trim().is_empty() {
    status.set_text("已保存");
    let queued = state.queued_completions.take();
    on_complete(true);
    for completion in queued {
      completion(true);
    }
    return;
  }
  *state.saving.borrow_mut() = true;
  status.set_text("正在保存…");
  state.overlay.begin();
  let state = Rc::clone(state);
  let status = status.clone();
  let selected_path = state.path.borrow().clone();
  let attachments = state.attachments.borrow().clone();
  let project = state
    .project_config
    .as_ref()
    .map(|config| config.project_root.clone());
  let version = state.edit_version.get();
  let save_buffer = buffer.clone();
  glib::MainContext::default().spawn_local(async move {
    let save_request =
      workspace::SaveRequest::new(project, selected_path, baseline, text.clone(), attachments);
    let result = run_workspace(&state, move |session| session.save_request(save_request)).await;
    *state.saving.borrow_mut() = false;
    match result {
      Ok(saved_path) => {
        state.overlay.finish("已保存", true, None);
        *state.path.borrow_mut() = saved_path;
        *state.baseline.borrow_mut() = Some(text);
        if state.edit_version.get() == version {
          status.set_text("已保存");
          let queued = state.queued_completions.take();
          on_complete(true);
          for completion in queued {
            completion(true);
          }
        } else {
          status.set_text("有未保存更改");
          save_document(&state, &save_buffer, &status, on_complete);
        }
      }
      Err(error) => {
        let detail = error.to_string();
        state.overlay.finish("保存失败", false, Some(&detail));
        status.set_text(&format!("保存失败：{detail}"));
        let queued = state.queued_completions.take();
        on_complete(false);
        for completion in queued {
          completion(false);
        }
      }
    }
  });
}

fn writer_has_document(state: &EditorState) -> bool {
  state.baseline.borrow().is_some()
}

fn writer_document_text(state: &Rc<EditorState>, body: &str) -> String {
  writer_text_with_baseline(
    state.writer_frontmatter.borrow().as_ref(),
    body,
    state.baseline.borrow().as_deref(),
  )
}

fn writer_text_with_baseline(
  fields: Option<&std::collections::BTreeMap<String, serde_yaml::Value>>,
  body: &str,
  baseline: Option<&str>,
) -> String {
  // Preserve comments, delimiter style and spacing when editing only the body.
  if let Some(original) = baseline
    && let Some((original_fields, original_body)) = split_capture_frontmatter(original)
    && fields == Some(&original_fields)
  {
    let prefix = &original[..original.len() - original_body.len()];
    if !body.is_empty() && !prefix.ends_with('\n') {
      let newline = if prefix.starts_with("---\r\n") {
        "\r\n"
      } else {
        "\n"
      };
      return format!("{prefix}{newline}{body}");
    }
    return format!("{prefix}{body}");
  }
  compose_writer_document(fields, body)
}

fn compose_writer_document(
  frontmatter: Option<&std::collections::BTreeMap<String, serde_yaml::Value>>,
  body: &str,
) -> String {
  let Some(frontmatter) = frontmatter else {
    return body.to_owned();
  };
  let Ok(yaml) = serde_yaml::to_string(&frontmatter) else {
    return body.to_owned();
  };
  format!("---\n{yaml}---\n\n{body}")
}

#[cfg(test)]
mod writer_document_tests {
  use super::{
    compose_writer_document, draft_title, form_field_value, split_capture_frontmatter,
    writer_text_with_baseline,
  };
  use serde_yaml::Value;
  use std::collections::BTreeMap;

  #[test]
  fn push_payload_keeps_generated_frontmatter_with_body() {
    assert_eq!(
      draft_title("![图](img.png)\n\n# A & B\n正文").as_deref(),
      Some("A & B")
    );
    assert_eq!(
      form_field_value("title", "true"),
      Value::String("true".into())
    );
    assert_eq!(
      form_field_value("tags", "Rust， GTK, "),
      Value::Sequence(vec![
        Value::String("Rust".into()),
        Value::String("GTK".into())
      ])
    );
    assert_eq!(
      form_field_value("category", "桌面，"),
      Value::String("桌面".into())
    );
    let fields = BTreeMap::from([
      ("date".to_owned(), Value::String("today".into())),
      ("title".to_owned(), Value::String("A title".into())),
    ]);

    assert_eq!(
      compose_writer_document(Some(&fields), "正文"),
      "---\ndate: today\ntitle: A title\n---\n\n正文"
    );
  }

  #[test]
  fn documents_without_frontmatter_keep_plain_body() {
    assert_eq!(compose_writer_document(None, "正文"), "正文");
  }

  #[test]
  fn browsing_and_body_edits_preserve_the_original_header() {
    let header = "---\r\ntitle: 'A & B' # keep\r\ncustom: [a, b]\r\n...\r\n\r\n";
    let source = format!("{header}正文\r\n");
    let (fields, body) = split_capture_frontmatter(&source).unwrap();
    assert_eq!(body, "正文\r\n");
    assert_eq!(
      writer_text_with_baseline(Some(&fields), body, Some(&source)),
      source
    );
    assert_eq!(
      writer_text_with_baseline(Some(&fields), "新正文", Some(&source)),
      format!("{header}新正文")
    );
    let empty = "---\ntitle: Example\n---";
    let (fields, body) = split_capture_frontmatter(empty).unwrap();
    assert_eq!(
      writer_text_with_baseline(Some(&fields), body, Some(empty)),
      empty
    );
    assert_eq!(
      writer_text_with_baseline(Some(&fields), "文字", Some(empty)),
      format!("{empty}\n文字")
    );
  }
}

fn cancel_writer_timer(state: &EditorState) {
  state
    .timer_generation
    .set(state.timer_generation.get().wrapping_add(1));
  state.timer.borrow_mut().take();
}

fn refresh_writer_info(state: &EditorState) {
  state.updating_writer_info.set(true);
  article_info::refresh(&state.article_info, state);
  let fields = state.writer_frontmatter.borrow();
  for (name, row) in state.writer_info_rows.borrow().iter() {
    let value = fields
      .as_ref()
      .and_then(|fields| fields.get(*name))
      .map(yaml_value_text);
    row.set_text(value.as_deref().unwrap_or_default());
  }
  state.updating_writer_info.set(false);
}

fn set_writer_document(state: &Rc<EditorState>, buffer: &gtk::TextBuffer, text: &str) {
  cancel_writer_timer(state);
  state
    .document_id
    .set(state.document_id.get().wrapping_add(1));
  state.existing_materials.borrow_mut().clear();
  state
    .convert_button
    .set_sensitive(writer_has_document(state));
  state.preview_button.set_active(false);
  let (fields, body) =
    split_capture_frontmatter(text).map_or((None, text), |(fields, body)| (Some(fields), body));
  *state.writer_frontmatter.borrow_mut() = fields;
  state.updating_writer_info.set(true);
  buffer.set_text(body);
  buffer.place_cursor(&buffer.start_iter());
  refresh_writer_info(state);
  refresh_writer_materials(state);
  if state.project_config.is_some() && text.contains("![") {
    let state = Rc::clone(state);
    let id = state.document_id.get();
    let path = state.path.borrow().clone();
    let markdown = text.to_owned();
    glib::MainContext::default().spawn_local(async move {
      if let Ok(mut items) = run_workspace(&state, move |session| {
        session.document_attachments(&path, &markdown)
      })
      .await
        && id == state.document_id.get()
      {
        items.retain(|item| {
          !state
            .attachments
            .borrow()
            .iter()
            .any(|other| other.path == item.path)
        });
        *state.existing_materials.borrow_mut() = items;
        refresh_writer_materials(&state);
        if state.preview_button.is_active() {
          state.preview_button.set_active(false);
          state.preview_button.set_active(true);
        }
      }
    });
  }
}

fn managed_documents(
  session: &workspace::Session,
  catalog: &workspace::Catalog,
  config: Option<&project_config::ProjectConfig>,
) -> Vec<management::ManagedDocument> {
  let sources = catalog
    .notes
    .iter()
    .filter_map(|entry| session.read(&entry.path).ok())
    .map(|document| (document.path, document.text))
    .collect::<std::collections::BTreeMap<_, _>>();
  let mut classifications = config.map(|config| explo::classify_catalog(config, &sources));
  catalog
    .notes
    .iter()
    .map(|entry| {
      let text = sources.get(&entry.path);
      let classification = match &mut classifications {
        Some(Ok(items)) => items
          .remove(&entry.path)
          .map(|result| result.map_err(|error| error.to_string())),
        Some(Err(error)) => Some(Err(error.to_string())),
        None => None,
      };
      let (collection, explanation, state) = match classification {
        Some(Ok(classification)) => {
          let collection = classification
            .collection
            .clone()
            .or_else(|| {
              // Some projects have no timeline index yet. A unique creation
              // directory still identifies the local collection in the manager.
              if classification.kind != explo::ContentKind::Page {
                return None;
              }
              conversion::directory_collection(config?, &entry.path).map(str::to_owned)
            })
            .unwrap_or_else(|| "other".to_owned());
          let state = if classification.kind == explo::ContentKind::Ambiguous {
            "分类待确认".to_owned()
          } else if classification.draft {
            "草稿".to_owned()
          } else if classification.hidden {
            "隐藏".to_owned()
          } else if classification.visible {
            "可见".to_owned()
          } else {
            "待发布".to_owned()
          };
          let mut reasons = classification.reasons;
          if let Some(collection) = classification.collection {
            reasons.push(format!("配置集合：{collection}"));
          }
          reasons.extend(classification.warnings);
          (collection, reasons.join("；"), state)
        }
        Some(Err(error)) => (
          "other".to_owned(),
          format!("Explo 分类失败：{error}"),
          "分类待确认".to_owned(),
        ),
        None => (
          "other".to_owned(),
          if config.is_some() {
            "无法读取文档进行 Explo 分类".to_owned()
          } else {
            "未启用项目分类".to_owned()
          },
          "本地文档".to_owned(),
        ),
      };
      let (categories, tags) = text
        .map(|text| management::metadata_terms(text))
        .unwrap_or_default();
      management::ManagedDocument {
        path: entry.path.clone(),
        title: entry.title.clone(),
        collection,
        classification: explanation,
        state,
        categories,
        tags,
      }
    })
    .collect()
}

const CAPTURE_RESUME_FILE: &str = "capture-resume.txt";
const CAPTURE_LAST_FILE: &str = "capture-last.txt";

fn capture_resume_path(data_dir: &std::path::Path) -> PathBuf {
  data_dir.join(CAPTURE_RESUME_FILE)
}

fn capture_last_path(data_dir: &std::path::Path) -> PathBuf {
  data_dir.join(CAPTURE_LAST_FILE)
}

fn write_capture_last(data_dir: &std::path::Path, path: &std::path::Path) {
  let marker = capture_last_path(data_dir);
  let temporary = marker.with_extension("tmp");
  if std::fs::write(&temporary, path.to_string_lossy().as_bytes()).is_ok() {
    let _ = std::fs::rename(temporary, marker);
  }
}

fn read_capture_last(data_dir: &std::path::Path) -> Option<PathBuf> {
  let path = PathBuf::from(
    std::fs::read_to_string(capture_last_path(data_dir))
      .ok()?
      .trim(),
  );
  (!path.as_os_str().is_empty()).then_some(path)
}

fn write_capture_resume(data_dir: &std::path::Path, path: &std::path::Path, text: &str) {
  let marker = capture_resume_path(data_dir);
  let payload = format!(
    "{}\n{}\n{}",
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |duration| duration.as_secs()),
    path.to_string_lossy(),
    text
  );
  let temporary = marker.with_extension("tmp");
  if std::fs::write(&temporary, payload).is_ok() {
    let _ = std::fs::rename(temporary, marker);
  }
}

fn clear_capture_resume(data_dir: &std::path::Path) {
  let _ = std::fs::remove_file(capture_resume_path(data_dir));
}

fn read_capture_resume(data_dir: &std::path::Path) -> Option<(PathBuf, String)> {
  let marker = capture_resume_path(data_dir);
  let payload = std::fs::read_to_string(&marker).ok()?;
  let mut lines = payload.splitn(3, '\n');
  let updated = lines.next()?.parse::<u64>().ok()?;
  let path = PathBuf::from(lines.next()?.trim());
  let text = lines.next().unwrap_or_default().to_owned();
  let now = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |duration| duration.as_secs());
  if now.saturating_sub(updated) >= 10 * 60 || path.as_os_str().is_empty() {
    clear_capture_resume(data_dir);
    return None;
  }
  Some((path, text))
}

fn split_capture_frontmatter(
  text: &str,
) -> Option<(std::collections::BTreeMap<String, serde_yaml::Value>, &str)> {
  let (fields, body) = explo::parse_frontmatter(text).ok()?;
  if body.len() == text.len() {
    return None;
  }
  let frontmatter = if fields.is_null() {
    Default::default()
  } else {
    serde_yaml::from_value(fields).ok()?
  };
  let body = body
    .strip_prefix("\r\n")
    .or_else(|| body.strip_prefix('\n'))
    .unwrap_or(body);
  Some((frontmatter, body))
}

fn capture_form_values(
  entries: &std::collections::BTreeMap<String, CaptureField>,
) -> std::collections::BTreeMap<String, serde_yaml::Value> {
  entries
    .iter()
    .filter_map(|(name, field)| {
      let value = match field {
        CaptureField::Text(entry) => {
          let text = entry.text().to_string();
          (!text.trim().is_empty()).then(|| form_field_value(name, &text))
        }
        CaptureField::Toggle(row) => Some(serde_yaml::Value::Bool(row.is_active())),
      }?;
      Some((name.clone(), value))
    })
    .collect()
}

fn add_capture_field_to_group(group: &adw::PreferencesGroup, field: &CaptureField) {
  match field {
    CaptureField::Text(entry) => group.add(entry),
    CaptureField::Toggle(row) => group.add(row),
  }
}

fn add_capture_field_to_expander(row: &adw::ExpanderRow, field: &CaptureField) {
  match field {
    CaptureField::Text(entry) => row.add_row(entry),
    CaptureField::Toggle(field_row) => row.add_row(field_row),
  }
}

fn refresh_capture_materials(grid: &gtk::Grid, attachments: &[workspace::Attachment]) {
  while let Some(child) = grid.first_child() {
    grid.remove(&child);
  }
  if attachments.is_empty() {
    let empty = Label::new(Some("可粘贴或拖入图片"));
    empty.add_css_class("dim-label");
    empty.set_xalign(0.0);
    grid.attach(&empty, 0, 0, 2, 1);
    return;
  }
  for (index, attachment) in attachments.iter().rev().enumerate() {
    let bytes = glib::Bytes::from(attachment.bytes.as_slice());
    let stream = gtk::gio::MemoryInputStream::from_bytes(&bytes);
    if let Ok(thumbnail) = gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
      &stream,
      44,
      44,
      true,
      None::<&gtk::gio::Cancellable>,
    ) {
      let picture = gtk::Picture::for_paintable(&gtk::gdk::Texture::for_pixbuf(&thumbnail));
      picture.set_size_request(44, 44);
      grid.attach(&picture, 0, index as i32, 1, 1);
    } else {
      let icon = gtk::Image::from_icon_name("image-x-generic-symbolic");
      icon.set_pixel_size(28);
      icon.set_size_request(44, 44);
      grid.attach(&icon, 0, index as i32, 1, 1);
    }
    let name = attachment
      .path
      .file_name()
      .and_then(|name| name.to_str())
      .unwrap_or("材料");
    let details = gtk::Box::new(Orientation::Vertical, 2);
    details.set_valign(gtk::Align::Center);
    details.set_hexpand(true);
    let title = Label::new(Some(name));
    title.set_xalign(0.0);
    title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    title.set_max_width_chars(18);
    details.append(&title);
    if let Some(directory) = attachment.path.parent()
      && !directory.as_os_str().is_empty()
    {
      let location = Label::new(Some(&directory.to_string_lossy()));
      location.set_xalign(0.0);
      location.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
      location.set_max_width_chars(22);
      location.add_css_class("caption");
      location.add_css_class("dim-label");
      details.append(&location);
    }
    details.set_tooltip_text(Some(&attachment.path.to_string_lossy()));
    grid.attach(&details, 1, index as i32, 1, 1);
  }
}

async fn push_capture_document(
  state: &Rc<EditorState>,
  path: PathBuf,
  text: String,
  feedback: CapturePushUi,
) {
  use futures_util::StreamExt;

  let state = Rc::clone(state);
  feedback.phase("保存中");
  let (phase_sender, mut phase_receiver) =
    futures_channel::mpsc::unbounded::<workspace::SyncPhase>();
  let phase_feedback = feedback.clone();
  glib::MainContext::default().spawn_local(async move {
    while let Some(phase) = phase_receiver.next().await {
      phase_feedback.phase_if_busy(capture_phase_label(&phase));
    }
  });
  let message = format!("Update {}", path.display());
  let last_path = path.clone();
  let data_dir = state.data_dir.clone();
  match run_workspace(&state, move |session| {
    if session.load(&path)?.text != text {
      return Err(storage::StorageError::Conflict(path));
    }
    session.save_and_push_with_progress(text, Vec::new(), message, move |phase| {
      let _ = phase_sender.unbounded_send(phase);
    })
  })
  .await
  {
    Ok(outcome) => match outcome.state {
      workspace::SyncState::Pushed => {
        write_capture_last(&data_dir, &last_path);
        clear_capture_resume(&data_dir);
        feedback.finish("已推送", None, true)
      }
      workspace::SyncState::CommitOnly => feedback.finish("已提交", None, true),
      workspace::SyncState::PendingPush(error) => feedback.finish(
        &capture_failure_summary("推送失败", &error),
        Some(&error),
        false,
      ),
      workspace::SyncState::Conflict(error) => feedback.finish(
        &capture_failure_summary("合并冲突", &error),
        Some(&error),
        false,
      ),
    },
    Err(error) => {
      let summary = feedback.failure_label();
      feedback.finish(
        &capture_failure_summary(summary, &error),
        Some(&error),
        false,
      );
    }
  }
}

fn capture_failure_summary(prefix: &str, detail: &str) -> String {
  let normalized = detail.to_lowercase();
  let reason = if normalized.contains("timed out") || detail.contains("超时") {
    Some("网络超时")
  } else if normalized.contains("authentication failed")
    || normalized.contains("permission denied")
    || normalized.contains("publickey")
  {
    Some("认证失败")
  } else if normalized.contains("remote rejected")
    || normalized.contains("remote rejection")
    || normalized.contains("pre-receive hook declined")
  {
    Some("远端拒绝")
  } else if normalized.contains("could not resolve host")
    || normalized.contains("connection refused")
    || normalized.contains("network is unreachable")
  {
    Some("网络连接失败")
  } else {
    None
  };
  reason.map_or_else(|| prefix.to_owned(), |reason| format!("{prefix}：{reason}"))
}

fn capture_phase_label(phase: &workspace::SyncPhase) -> &'static str {
  match phase {
    workspace::SyncPhase::Saving => "保存中",
    workspace::SyncPhase::Committing => "提交中",
    workspace::SyncPhase::Fetching => "检查远端",
    workspace::SyncPhase::Integrating => "合并中",
    workspace::SyncPhase::Pushing => "推送中",
  }
}

fn collection_label(collection: &str) -> &str {
  match collection {
    "update" | "updates" => "动态",
    "post" | "posts" | "article" | "articles" => "文章",
    "other" => "其他",
    "doc" | "docs" => "文档",
    other => other,
  }
}

fn decorate_button(button: &Button, icon_name: &str, label: &str) {
  let content = gtk::Box::new(Orientation::Horizontal, 6);
  let icon = gtk::Image::from_icon_name(icon_name);
  let text = Label::new(Some(label));
  content.append(&icon);
  content.append(&text);
  button.set_child(Some(&content));
  button.set_tooltip_text(Some(label));
}

fn show_writer_yaml_editor(
  parent: &adw::ApplicationWindow,
  state: &Rc<EditorState>,
  buffer: &gtk::TextBuffer,
  status: &Label,
) {
  let window = adw::Window::builder()
    .transient_for(parent)
    .modal(true)
    .title("编辑 YAML")
    .default_width(480)
    .default_height(360)
    .build();
  let root = gtk::Box::new(Orientation::Vertical, 0);
  let header = adw::HeaderBar::new();
  let save = Button::with_label("应用");
  save.add_css_class("suggested-action");
  header.pack_end(&save);
  let editor = TextView::new();
  editor.set_monospace(true);
  editor.set_wrap_mode(gtk::WrapMode::WordChar);
  if let Some(frontmatter) = state.writer_frontmatter.borrow().as_ref() {
    if let Ok(yaml) = serde_yaml::to_string(&frontmatter) {
      editor.buffer().set_text(&yaml);
    }
  }
  let scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(&editor)
    .build();
  root.append(&header);
  root.append(&scroll);
  window.set_content(Some(&root));
  let close = window.clone();
  let state = Rc::clone(state);
  let buffer = buffer.clone();
  let status = status.clone();
  save.connect_clicked(move |_| {
    let yaml = editor
      .buffer()
      .text(
        &editor.buffer().start_iter(),
        &editor.buffer().end_iter(),
        true,
      )
      .to_string();
    let fields =
      match serde_yaml::from_str::<std::collections::BTreeMap<String, serde_yaml::Value>>(&yaml) {
        Ok(fields) => fields,
        Err(error) => {
          status.set_text(&format!("YAML 无效：{error}"));
          return;
        }
      };
    match serde_yaml::to_string(&fields) {
      Ok(_) => {
        *state.writer_frontmatter.borrow_mut() = Some(fields);
        state
          .edit_version
          .set(state.edit_version.get().wrapping_add(1));
        refresh_writer_info(&state);
        status.set_text("已应用 YAML");
        save_document(&state, &buffer, &status, |_| {});
        close.close();
      }
      Err(error) => status.set_text(&format!("YAML 无法序列化：{error}")),
    }
  });
  window.present();
}

fn show_collection_chooser(
  parent: &adw::ApplicationWindow,
  config: &project_config::ProjectConfig,
  state: &Rc<EditorState>,
  buffer: &gtk::TextBuffer,
  status: &Label,
  draft_body: String,
) {
  let chooser = adw::Window::builder()
    .transient_for(parent)
    .modal(true)
    .title("新建内容")
    .default_width(480)
    .default_height(420)
    .build();
  let root = gtk::Box::new(Orientation::Vertical, 0);
  let header = adw::HeaderBar::new();
  header.set_title_widget(Some(&Label::new(Some("选择内容类型"))));
  let group = adw::PreferencesGroup::new();
  group.set_title("项目内容");
  for (collection, rule) in &config.collections {
    let row = plain_action_row();
    row.set_title(&collection_label(collection));
    row.set_subtitle(&format!(
      "保存到：{}",
      project_relative_source_path(config, std::path::Path::new(&rule.create.directory))
    ));
    let create = Button::with_label("新建");
    row.add_suffix(&create);
    let parent = parent.clone();
    let chooser_window = chooser.clone();
    let config = config.clone();
    let collection = collection.clone();
    let state = Rc::clone(state);
    let buffer = buffer.clone();
    let status = status.clone();
    let draft_body = draft_body.clone();
    create.connect_clicked(move |_| {
      chooser_window.close();
      show_document_form(
        &parent,
        &config,
        &collection,
        &state,
        &buffer,
        &status,
        draft_body.clone(),
      );
    });
    group.add(&row);
  }
  let content = gtk::Box::new(Orientation::Vertical, 12);
  content.set_margin_top(12);
  content.set_margin_bottom(12);
  content.set_margin_start(12);
  content.set_margin_end(12);
  content.append(&group);
  let scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(&content)
    .build();
  root.append(&header);
  root.append(&scroll);
  chooser.set_content(Some(&root));
  chooser.present();
}

fn draft_title(body: &str) -> Option<String> {
  body
    .lines()
    .map(|line| line.trim().trim_start_matches('#').trim())
    .find(|line| !line.is_empty() && !line.starts_with("!["))
    .map(|line| line.chars().take(72).collect())
}

fn creation_field_text(name: &str, value: &serde_yaml::Value) -> String {
  if matches!(name, "categories" | "category" | "tags" | "tag")
    && let Some(items) = value.as_sequence()
    && items.iter().all(serde_yaml::Value::is_string)
  {
    return items
      .iter()
      .filter_map(serde_yaml::Value::as_str)
      .collect::<Vec<_>>()
      .join("，");
  }
  yaml_value_text(value)
}

fn show_document_form(
  parent: &adw::ApplicationWindow,
  config: &project_config::ProjectConfig,
  collection: &str,
  state: &Rc<EditorState>,
  buffer: &gtk::TextBuffer,
  status: &Label,
  draft_body: String,
) {
  let Some(rule) = config.collections.get(collection) else {
    status.set_text("项目配置中找不到该内容类型");
    return;
  };
  let window = adw::Window::builder()
    .transient_for(parent)
    .modal(true)
    .title(format!("新建{}", collection_label(collection)))
    .default_width(560)
    .default_height(620)
    .build();
  let root = gtk::Box::new(Orientation::Vertical, 0);
  let header = adw::HeaderBar::new();
  header.set_title_widget(Some(&Label::new(Some(&format!(
    "新建{}",
    collection_label(collection)
  )))));
  let content = gtk::Box::new(Orientation::Vertical, 12);
  content.set_margin_top(12);
  content.set_margin_bottom(12);
  content.set_margin_start(12);
  content.set_margin_end(12);
  let fields = adw::PreferencesGroup::new();
  let more = adw::ExpanderRow::new();
  more.set_title("更多信息");
  let mut defaults = rule.create.form_defaults();
  if !writer_has_document(state) {
    for (name, row) in state.writer_info_rows.borrow().iter() {
      let text = row.text();
      if !text.trim().is_empty() {
        defaults.insert(name.to_string(), form_field_value(name, &text));
      }
    }
    if !defaults.contains_key("title")
      && let Some(title) = draft_title(&draft_body)
    {
      defaults.insert("title".into(), serde_yaml::Value::String(title));
    }
  }
  let mut entries = std::collections::BTreeMap::new();
  let mut has_extra = false;
  for field in rule
    .create
    .required_fields
    .iter()
    .chain(rule.create.optional_fields.iter())
    .chain(defaults.keys())
  {
    if entries.contains_key(field) {
      continue;
    }
    let required = rule.create.required_fields.contains(field);
    let title = metadata_field_label(field, required);
    let default = defaults.get(field);
    let control = if matches!(field.as_str(), "draft" | "hidden" | "pinned")
      || default.is_some_and(serde_yaml::Value::is_bool)
    {
      let row = adw::SwitchRow::builder()
        .use_markup(false)
        .title(&title)
        .active(
          default
            .and_then(serde_yaml::Value::as_bool)
            .unwrap_or(false),
        )
        .build();
      CaptureField::Toggle(row)
    } else {
      let row = adw::EntryRow::builder()
        .use_markup(false)
        .title(&title)
        .activates_default(true)
        .build();
      if let Some(value) = default {
        row.set_text(&creation_field_text(field, value));
      }
      if matches!(field.as_str(), "categories" | "category" | "tags" | "tag") {
        row.set_tooltip_text(Some("多个名称用逗号分隔"));
      }
      CaptureField::Text(row)
    };
    if required || matches!(field.as_str(), "title" | "date" | "draft") {
      add_capture_field_to_group(&fields, &control);
    } else {
      add_capture_field_to_expander(&more, &control);
      has_extra = true;
    }
    entries.insert(field.clone(), control);
  }
  if has_extra {
    fields.add(&more);
  }
  let entries = Rc::new(entries);
  let validation = Label::new(None);
  validation.set_xalign(0.0);
  validation.set_wrap(true);
  validation.set_wrap_mode(gtk::pango::WrapMode::WordChar);
  validation.add_css_class("error");
  let destination = adw::PreferencesGroup::new();
  let document_row = plain_action_row();
  document_row.set_title("文档位置");
  let attachments = plain_action_row();
  attachments.set_title("附件目录");
  for row in [&document_row, &attachments] {
    row.set_subtitle_selectable(true);
    destination.add(row);
  }
  header.set_show_start_title_buttons(false);
  header.set_show_end_title_buttons(false);
  let cancel = Button::with_label("取消");
  let create = Button::with_label("创建并编辑");
  create.add_css_class("suggested-action");
  header.pack_start(&cancel);
  header.pack_end(&create);
  window.set_default_widget(Some(&create));
  content.append(&fields);
  content.append(&destination);
  content.append(&validation);
  let scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(&content)
    .build();
  root.append(&header);
  root.append(&scroll);
  window.set_content(Some(&root));
  let close_window = window.downgrade();
  cancel.connect_clicked(move |_| {
    if let Some(window) = close_window.upgrade() {
      window.close();
    }
  });
  let keys = gtk::EventControllerKey::new();
  let close_window = window.downgrade();
  keys.connect_key_pressed(move |_, key, _, _| {
    if key == gtk::gdk::Key::Escape
      && let Some(window) = close_window.upgrade()
    {
      window.close();
      return glib::Propagation::Stop;
    }
    glib::Propagation::Proceed
  });
  window.add_controller(keys);

  let config = config.clone();
  let collection_name = collection.to_owned();
  let creation = rule.create.clone();
  let values = {
    let required = rule.create.required_fields.clone();
    move |entries: &std::collections::BTreeMap<String, CaptureField>| {
      let mut values = capture_form_values(entries);
      for (key, control) in entries.iter() {
        match control {
          CaptureField::Text(row) => {
            if let Some(default) = defaults.get(key)
              && row.text().as_str() == creation_field_text(key, default)
            {
              values.insert(key.clone(), default.clone());
            }
          }
          CaptureField::Toggle(row)
            if !row.is_active() && !defaults.contains_key(key) && !required.contains(key) =>
          {
            values.remove(key);
          }
          _ => {}
        }
      }
      values
    }
  };
  let update_paths = {
    let config = config.clone();
    let creation = creation.clone();
    let collection = collection_name.clone();
    let values = values.clone();
    let validation = validation.clone();
    let create = create.downgrade();
    let entries = Rc::downgrade(&entries);
    Rc::new(move || {
      let Some(create) = create.upgrade() else {
        return;
      };
      let Some(entries) = entries.upgrade() else {
        return;
      };
      validation.set_text("");
      match creation.document_from_form(&collection, values(&entries)) {
        Ok(document) => {
          create.set_sensitive(document.missing_required_fields.is_empty());
          document_row.set_subtitle(&project_relative_source_path(&config, &document.path));
          attachments.set_subtitle(&project_relative_source_path(
            &config,
            &document.attachments_directory,
          ));
        }
        Err(error) => {
          create.set_sensitive(false);
          document_row.set_subtitle("待确定");
          attachments.set_subtitle("待确定");
          validation.set_text(&error.to_string());
        }
      }
    })
  };
  for control in entries.values() {
    let update = Rc::clone(&update_paths);
    match control {
      CaptureField::Text(row) => row.connect_changed(move |_| update()),
      CaptureField::Toggle(row) => row.connect_active_notify(move |_| update()),
    };
  }
  update_paths();
  if let Some(title) = entries.get("title").and_then(CaptureField::text_entry) {
    title.grab_focus();
    title.select_region(0, -1);
  }
  let state_for_create = Rc::clone(state);
  let buffer_for_create = buffer.clone();
  let status_for_create = status.clone();
  let window_for_create = window.downgrade();
  let parent_for_create = parent.clone();
  let validation_for_create = validation.clone();
  let draft_body_for_create = draft_body;
  create.connect_clicked(move |button| {
    let Some(window) = window_for_create.upgrade() else {
      return;
    };
    let values = values(&entries);
    let created = match creation.document_from_form(&collection_name, values) {
      Ok(created) => created,
      Err(error) => {
        validation_for_create.set_text(&error.to_string());
        return;
      }
    };
    if !created.missing_required_fields.is_empty() {
      validation_for_create.set_text(&format!(
        "请填写必填字段：{}",
        created.missing_required_fields.join("、")
      ));
      return;
    }
    let yaml = match serde_yaml::to_string(&created.frontmatter) {
      Ok(yaml) => yaml,
      Err(error) => {
        validation_for_create.set_text(&format!("无法生成文档字段：{error}"));
        return;
      }
    };
    let text = format!("---\n{yaml}---\n\n{draft_body_for_create}");
    let path = created.path.clone();
    let state = Rc::clone(&state_for_create);
    let buffer = buffer_for_create.clone();
    let status = status_for_create.clone();
    let parent = parent_for_create.clone();
    button.set_sensitive(false);
    button.set_label("正在创建");
    window.set_sensitive(false);
    window.set_deletable(false);
    let button = button.clone();
    let validation = validation_for_create.clone();
    let config_for_job = config.clone();
    glib::MainContext::default().spawn_local(async move {
      let save_path = path.clone();
      let save_text = text.clone();
      let project_root = config_for_job.project_root.clone();
      let result = run_workspace(&state, move |session| {
        session.create_request(workspace::SaveRequest::new(
          Some(project_root),
          save_path,
          None,
          save_text,
          Vec::new(),
        ))
      })
      .await;
      window.set_deletable(true);
      window.set_sensitive(true);
      button.set_sensitive(true);
      button.set_label("创建并编辑");
      match result {
        Ok(saved_path) => {
          *state.path.borrow_mut() = saved_path;
          *state.baseline.borrow_mut() = Some(text.clone());
          *state.attachments_directory.borrow_mut() = Some(created.attachments_directory.clone());
          state.attachments.borrow_mut().clear();
          refresh_writer_materials(&state);
          if let Some(editor) = state.editor.borrow().as_ref() {
            editor.set_sensitive(true);
          }
          if let Some(save_button) = state.save_button.borrow().as_ref() {
            save_button.set_sensitive(true);
          }
          set_writer_document(&state, &buffer, &text);
          buffer.place_cursor(&buffer.end_iter());
          status.set_text("已在本地创建");
          refresh_open_manager(&state);
          window.close();
          parent.present();
          if let Some(editor) = state.editor.borrow().as_ref() {
            editor.grab_focus();
          }
        }
        Err(error) => validation.set_text(&format!("创建失败：{error}")),
      }
    });
  });
  window.present();
}

fn yaml_value_text(value: &serde_yaml::Value) -> String {
  match value {
    serde_yaml::Value::String(text) => text.clone(),
    _ => serde_yaml::to_string(value)
      .unwrap_or_default()
      .trim()
      .to_owned(),
  }
}

fn metadata_field_label(field: &str, required: bool) -> String {
  let label = match field {
    "title" => "标题",
    "date" => "日期",
    "updated" => "更新时间",
    "slug" => "网址名称",
    "permalink" => "自定义网址",
    "description" => "摘要",
    "category" | "categories" => "分类",
    "tag" | "tags" => "标签",
    "cover" => "封面图片",
    "pinned" => "置顶",
    "hidden" => "隐藏此内容",
    "draft" => "草稿",
    "publish_at" => "定时发布时间",
    "location" => "地点",
    "layout" => "页面样式",
    "author" => "作者",
    "keywords" => "关键词",
    other => {
      return format!(
        "{}（配置字段：{other}）",
        if required {
          "必填信息"
        } else {
          "可选信息"
        }
      );
    }
  };
  if required {
    format!("{label}（必填）")
  } else {
    label.to_owned()
  }
}

fn form_field_value(field: &str, text: &str) -> serde_yaml::Value {
  let text = text.trim();
  if matches!(
    field,
    "title" | "location" | "description" | "slug" | "permalink" | "author" | "cover"
  ) {
    return serde_yaml::Value::String(text.to_owned());
  }
  if matches!(field, "category" | "categories" | "tag" | "tags") && !text.starts_with('[') {
    let values = text
      .split([',', '，'])
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .map(|value| serde_yaml::Value::String(value.to_owned()))
      .collect::<Vec<_>>();
    if matches!(field, "tag" | "tags") || values.len() > 1 {
      return serde_yaml::Value::Sequence(values);
    }
    return values.into_iter().next().unwrap_or(serde_yaml::Value::Null);
  }
  serde_yaml::from_str(text).unwrap_or_else(|_| serde_yaml::Value::String(text.to_owned()))
}

fn project_relative_source_path(
  config: &project_config::ProjectConfig,
  source_relative_path: &std::path::Path,
) -> String {
  let absolute_path = config.source_root.join(source_relative_path);
  absolute_path
    .strip_prefix(&config.project_root)
    .unwrap_or(&absolute_path)
    .display()
    .to_string()
}

fn render_writer(
  state: &EditorState,
  preview: &preview::WebPreview,
  body: &str,
) -> Result<(), preview::PreviewError> {
  materials::render(
    preview,
    body,
    &state.path.borrow(),
    state
      .existing_materials
      .borrow()
      .iter()
      .chain(state.attachments.borrow().iter()),
  )
}

fn refresh_writer_materials(state: &Rc<EditorState>) {
  let Some(list) = state.writer_materials.borrow().as_ref().cloned() else {
    return;
  };
  while let Some(child) = list.first_child() {
    list.remove(&child);
  }
  let attachments = state.attachments.borrow();
  let existing = state.existing_materials.borrow();
  if attachments.is_empty() && existing.is_empty() {
    let empty = Label::new(Some("暂无材料"));
    empty.add_css_class("dim-label");
    list.append(&empty);
    return;
  }
  for attachment in existing.iter().chain(attachments.iter()) {
    let row = plain_action_row();
    row.set_title(
      &attachment
        .path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| attachment.path.display().to_string()),
    );
    row.set_subtitle(&format!("{} bytes", attachment.bytes.len()));
    if let Ok(texture) = gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&attachment.bytes)) {
      let picture = gtk::Picture::for_paintable(&texture);
      picture.set_size_request(48, 48);
      picture.set_can_shrink(true);
      row.add_prefix(&picture);
    } else {
      let image = gtk::Image::from_icon_name("image-x-generic-symbolic");
      row.add_prefix(&image);
    }
    list.append(&row);
  }
}

fn relative_path(from: &std::path::Path, to: &std::path::Path) -> PathBuf {
  let from_components = from.components().collect::<Vec<_>>();
  let to_components = to.components().collect::<Vec<_>>();
  let shared = from_components
    .iter()
    .zip(&to_components)
    .take_while(|(left, right)| left == right)
    .count();
  let mut relative = PathBuf::new();
  for component in &from_components[shared..] {
    if matches!(component, std::path::Component::Normal(_)) {
      relative.push("..");
    }
  }
  for component in &to_components[shared..] {
    if let std::path::Component::Normal(value) = component {
      relative.push(value);
    }
  }
  relative
}

fn push_document(state: &Rc<EditorState>, buffer: &gtk::TextBuffer, status: &Label) {
  use futures_util::StreamExt;

  if state.project_config.is_none() {
    status.set_text("需要配置有效的 Ngwg 项目才能推送");
    return;
  }
  let text = buffer
    .text(&buffer.start_iter(), &buffer.end_iter(), true)
    .to_string();
  let text = writer_document_text(state, &text);
  let path = state.path.borrow().clone();
  if state.baseline.borrow().is_none() && text.trim().is_empty() {
    status.set_text("先选择内容类型并创建文档");
    return;
  }
  let message = format!("Update {}", path.display());
  let attachments = state.attachments.borrow().clone();
  state.overlay.begin();
  let state = Rc::clone(state);
  let status = status.clone();
  let (phase_sender, mut phase_receiver) =
    futures_channel::mpsc::unbounded::<workspace::SyncPhase>();
  let phase_status = status.clone();
  let phase_overlay = state.overlay.clone();
  glib::MainContext::default().spawn_local(async move {
    while let Some(phase) = phase_receiver.next().await {
      let label = capture_phase_label(&phase);
      phase_status.set_text(label);
      phase_overlay.phase(label);
    }
  });
  glib::MainContext::default().spawn_local(async move {
    match run_workspace(&state, move |session| {
      if session.load(&path)?.text != text {
        return Err(storage::StorageError::Conflict(path));
      }
      session.save_and_push_with_progress(text, attachments, message, move |phase| {
        let _ = phase_sender.unbounded_send(phase);
      })
    })
    .await
    {
      Ok(outcome) => match outcome.state {
        workspace::SyncState::Pushed => {
          if read_capture_resume(&state.data_dir)
            .is_some_and(|(path, _)| path == outcome.document_path)
          {
            clear_capture_resume(&state.data_dir);
          }
          state.overlay.finish("已推送", true, None);
          status.set_text("已推送")
        }
        workspace::SyncState::CommitOnly => {
          state.overlay.finish("已提交", true, None);
          status.set_text(&format!("已提交到 {}", outcome.branch,))
        }
        workspace::SyncState::PendingPush(error) => {
          state.overlay.finish("推送失败", false, Some(&error));
          status.set_text("推送待重试")
        }
        workspace::SyncState::Conflict(error) => {
          state.overlay.finish("合并冲突", false, Some(&error));
          status.set_text(&format!("合并冲突：{error}"))
        }
      },
      Err(error) => {
        let detail = error.to_string();
        state.overlay.finish("推送失败", false, Some(&detail));
        status.set_text(&format!("保存或推送失败：{detail}"))
      }
    }
  });
}

async fn run_workspace<T: Send + 'static>(
  state: &Rc<EditorState>,
  job: impl FnOnce(&mut workspace::Session) -> storage::Result<T> + Send + 'static,
) -> Result<T, String> {
  while state.workspace_busy.get() {
    glib::timeout_future(Duration::from_millis(4)).await;
  }
  state.workspace_busy.set(true);
  let mut workspace = state.workspace.replace(workspace::Workspace::default());
  let result = workspace.run(job).await;
  state.workspace.replace(workspace);
  state.workspace_busy.set(false);
  result
}

fn show_settings(app: &Application, state: &Rc<EditorState>) -> adw::PreferencesWindow {
  let window = adw::PreferencesWindow::builder()
    .application(app)
    .title("设置")
    .default_width(620)
    .default_height(520)
    .build();
  window.add(&state.preferences.page());
  let page = adw::PreferencesPage::new();
  page.set_title("项目与桌面");
  page.set_icon_name(Some("applications-system-symbolic"));

  let runtime = adw::PreferencesGroup::new();
  runtime.set_title("桌面");
  let portal = plain_action_row();
  portal.set_title("全局快捷键");
  portal.set_subtitle(&state.shortcuts_status.borrow());
  runtime.add(&portal);
  let shortcut_detail = state.shortcuts_detail.borrow();
  if !shortcut_detail.is_empty() {
    let details = adw::ExpanderRow::new();
    details.set_title("查看原因");
    let detail = plain_action_row();
    detail.set_title("错误信息");
    detail.set_subtitle(&shortcut_detail);
    details.add_row(&detail);
    runtime.add(&details);
  }
  drop(shortcut_detail);
  let desktop = desktop::Capabilities::detect();
  let wayland = plain_action_row();
  wayland.set_title("Wayland 与悬浮球");
  wayland.set_subtitle(if desktop.layer_shell {
    "layer-shell 可用"
  } else if desktop.wayland {
    "缺少 layer-shell"
  } else {
    "当前会话不是 Wayland"
  });
  runtime.add(&wayland);
  page.add(&runtime);

  let storage_group = adw::PreferencesGroup::new();
  storage_group.set_title("数据与后端");
  let data = plain_action_row();
  data.set_title("数据目录");
  data.set_subtitle(&state.data_dir.display().to_string());
  storage_group.add(&data);
  let backend = plain_action_row();
  backend.set_title("站点适配器");
  if let Some(config) = state.project_config.as_ref() {
    backend.set_subtitle(&config.adapter);
  } else if state.project_dir.is_some() {
    backend.set_subtitle("项目配置无效");
  } else {
    backend.set_subtitle("未选择项目");
  }
  storage_group.add(&backend);
  if let Some(config) = state.project_config.as_ref() {
    let collection = plain_action_row();
    collection.set_title("速记默认类型");
    collection.set_subtitle(if config.capture.default_collection.is_empty() {
      "未配置默认栏目"
    } else {
      collection_label(&config.capture.default_collection)
    });
    storage_group.add(&collection);
    let policy = match config.git.on_explicit_save {
      project_config::SyncPolicy::CommitOnly => "仅提交",
      project_config::SyncPolicy::IntegrateAndPush => "提交并推送",
    };
    for (name, value) in [
      ("远端", config.git.remote.as_str()),
      ("主分支", config.git.primary_branch.as_str()),
      ("手动保存", policy),
    ] {
      let row = plain_action_row();
      row.set_title(name);
      row.set_subtitle(value);
      storage_group.add(&row);
    }

    let locations = adw::PreferencesGroup::new();
    locations.set_title("内容保存位置");
    let source_root = plain_action_row();
    source_root.set_title("内容根目录");
    source_root.set_subtitle(&project_relative_source_path(
      config,
      std::path::Path::new(""),
    ));
    locations.add(&source_root);
    for (name, rule) in &config.collections {
      let row = plain_action_row();
      row.set_title(&collection_label(name));
      let destination =
        project_relative_source_path(config, std::path::Path::new(&rule.create.directory));
      let attachments =
        project_relative_source_path(config, std::path::Path::new(&rule.create.attachments));
      row.set_subtitle(&destination);
      locations.add(&row);
      let attachment_row = plain_action_row();
      attachment_row.set_title(&format!("{}附件", collection_label(name)));
      attachment_row.set_subtitle(&attachments);
      locations.add(&attachment_row);
    }
    page.add(&locations);
  }
  page.add(&storage_group);
  window.add(&page);
  window.present();
  window
}

fn show_git_panel(
  app: &Application,
  state: &Rc<EditorState>,
  buffer: &gtk::TextBuffer,
  status: &Label,
) {
  let window = adw::ApplicationWindow::builder()
    .application(app)
    .title("Ngwg Git 后端")
    .default_width(760)
    .default_height(560)
    .build();
  let root = gtk::Box::new(Orientation::Vertical, 10);
  root.set_margin_top(12);
  root.set_margin_bottom(12);
  root.set_margin_start(12);
  root.set_margin_end(12);
  let git_status = Label::new(Some("正在读取 Git 状态…"));
  git_status.set_xalign(0.0);
  git_status.set_selectable(true);
  let diff = TextView::new();
  diff.set_editable(false);
  diff.set_monospace(true);
  diff.set_wrap_mode(gtk::WrapMode::None);
  let diff_scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(&diff)
    .build();
  let message = gtk::Entry::builder()
    .placeholder_text("提交说明")
    .hexpand(true)
    .build();
  let actions = gtk::Box::new(Orientation::Horizontal, 8);
  let refresh = Button::with_label("刷新状态与差异");
  let commit = Button::with_label("提交当前文件");
  actions.append(&refresh);
  actions.append(&message);
  actions.append(&commit);
  root.append(&git_status);
  root.append(&diff_scroll);
  root.append(&actions);
  window.set_content(Some(&root));

  let refresh_state = Rc::clone(state);
  let refresh_path = state.path.borrow().clone();
  let refresh_status = git_status.clone();
  let refresh_diff = diff.buffer();
  let do_refresh = Rc::new(move || {
    let state = Rc::clone(&refresh_state);
    let path = refresh_path.clone();
    let status = refresh_status.clone();
    let diff = refresh_diff.clone();
    glib::MainContext::default().spawn_local(async move {
      let result = run_workspace(&state, move |session| {
        let git_status = session.git_status()?;
        let git_diff = session.git_diff(&path)?;
        let history = session.git_history(&path)?;
        Ok((git_status, git_diff, history))
      })
      .await;
      match result {
        Ok((text, changes, history)) => {
          status.set_text(&text);
          let changes = if changes.is_empty() {
            "当前文件没有未暂存差异".to_string()
          } else {
            changes
          };
          let history = if history.is_empty() {
            "最近提交：无".to_string()
          } else {
            format!(
              "最近提交：\n{}",
              history
                .iter()
                .map(|entry| format!(
                  "{}  {}",
                  &entry.commit[..entry.commit.len().min(10)],
                  entry.summary
                ))
                .collect::<Vec<_>>()
                .join("\n")
            )
          };
          diff.set_text(format!("{changes}\n\n{history}").as_str());
        }
        Err(error) => status.set_text(&format!("Git 后端不可用：{error}")),
      }
    });
  });
  let refresh_action = Rc::clone(&do_refresh);
  refresh.connect_clicked(move |_| refresh_action());
  do_refresh();

  let commit_state = Rc::clone(state);
  let commit_buffer = buffer.clone();
  let commit_status_label = status.clone();
  let commit_message = message.clone();
  let refresh_after = Rc::clone(&do_refresh);
  let commit_error_status = git_status.clone();
  commit.connect_clicked(move |_| {
    let text = commit_message.text().to_string();
    if text.trim().is_empty() {
      git_status.set_text("请填写提交说明");
      return;
    }
    let state = Rc::clone(&commit_state);
    let commit_message = text.clone();
    let refresh = Rc::clone(&refresh_after);
    let error_status = commit_error_status.clone();
    save_document(
      &commit_state,
      &commit_buffer,
      &commit_status_label,
      move |saved| {
        if !saved {
          return;
        }
        let path = state.path.borrow().clone();
        glib::MainContext::default().spawn_local(async move {
          match run_workspace(&state, move |session| {
            session.git_commit(&path, &commit_message)
          })
          .await
          {
            Ok(()) => {
              refresh();
            }
            Err(error) => error_status.set_text(&format!("提交失败：{error}")),
          }
        });
      },
    );
  });

  window.present();
}
