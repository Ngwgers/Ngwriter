//! Local desktop preferences. Project defaults and Git policy stay in ngwriter.yaml.
use adw::prelude::*;
use gtk::{gio, glib};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Theme {
  System,
  Light,
  Dark,
}

impl Theme {
  fn apply(self) {
    adw::StyleManager::default().set_color_scheme(match self {
      Self::System => adw::ColorScheme::Default,
      Self::Light => adw::ColorScheme::ForceLight,
      Self::Dark => adw::ColorScheme::ForceDark,
    });
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Values {
  theme: Theme,
  text_scale: u16,
  writer_monospace: bool,
  capture_monospace: bool,
  autosave_ms: u64,
  show_overlay: bool,
}

impl Default for Values {
  fn default() -> Self {
    Self {
      theme: Theme::System,
      text_scale: 100,
      writer_monospace: true,
      capture_monospace: false,
      autosave_ms: 800,
      show_overlay: true,
    }
  }
}

impl Values {
  fn load(path: &Path) -> io::Result<Self> {
    let bytes = match fs::read(path) {
      Ok(bytes) => bytes,
      Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
      Err(error) => return Err(error),
    };
    let mut values: Self = serde_yaml::from_slice(&bytes).map_err(io::Error::other)?;
    values.text_scale = values.text_scale.clamp(80, 200);
    values.autosave_ms = values.autosave_ms.clamp(300, 5000);
    Ok(values)
  }

  fn save(self, path: &Path) -> io::Result<()> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    let yaml = serde_yaml::to_string(&self).map_err(io::Error::other)?;
    file.write_all(yaml.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
  }
}

pub struct Preferences {
  path: PathBuf,
  values: Cell<Values>,
  writable: bool,
  saving: Cell<bool>,
  save_failed: Cell<bool>,
  error: glib::WeakRef<gtk::Label>,
  writer: glib::WeakRef<gtk::TextView>,
  capture: glib::WeakRef<gtk::TextView>,
  overlay: glib::WeakRef<gtk::ApplicationWindow>,
  css: gtk::CssProvider,
}

impl Preferences {
  pub fn load(data_dir: &Path) -> Rc<Self> {
    let path = data_dir.join("preferences.yaml");
    let result = Values::load(&path);
    if let Err(error) = &result {
      eprintln!("无法读取偏好设置：{error}");
    }
    let writable = result.is_ok();
    let values = result.unwrap_or_default();
    values.theme.apply();
    Rc::new(Self {
      path,
      values: Cell::new(values),
      writable,
      saving: Cell::new(false),
      save_failed: Cell::new(false),
      error: glib::WeakRef::new(),
      writer: glib::WeakRef::new(),
      capture: glib::WeakRef::new(),
      overlay: glib::WeakRef::new(),
      css: gtk::CssProvider::new(),
    })
  }

  pub fn bind_editors(&self, writer: &gtk::TextView, capture: &gtk::TextView) {
    self.writer.set(Some(writer));
    self.capture.set(Some(capture));
    gtk::style_context_add_provider_for_display(
      &writer.display(),
      &self.css,
      gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    for editor in [writer, capture] {
      editor.add_css_class("ngwriter-editor-body");
    }
    self.apply_text();
  }

  fn apply_text(&self) {
    let values = self.values.get();
    if let Some(editor) = self.writer.upgrade() {
      editor.set_monospace(values.writer_monospace);
    }
    if let Some(editor) = self.capture.upgrade() {
      editor.set_monospace(values.capture_monospace);
    }
    // Scale relative to the desktop font, including its accessibility settings.
    self.css.load_from_string(&format!(
      "textview.ngwriter-editor-body {{ font-size: {}%; }}",
      values.text_scale
    ));
  }

  pub fn bind_overlay(&self, overlay: &gtk::ApplicationWindow) {
    self.overlay.set(Some(overlay));
    overlay.set_visible(self.values.get().show_overlay);
  }

  pub fn autosave_delay(&self) -> Duration {
    Duration::from_millis(self.values.get().autosave_ms)
  }

  fn change(self: &Rc<Self>, edit: impl FnOnce(&mut Values)) {
    let old = self.values.get();
    let mut new = old;
    edit(&mut new);
    if old == new {
      return;
    }
    self.values.set(new);
    if new.theme != old.theme {
      new.theme.apply();
    }
    if new.show_overlay != old.show_overlay
      && let Some(overlay) = self.overlay.upgrade()
    {
      overlay.set_visible(new.show_overlay);
    }
    if new.text_scale != old.text_scale
      || new.writer_monospace != old.writer_monospace
      || new.capture_monospace != old.capture_monospace
    {
      self.apply_text();
    }
    // Preserve unreadable settings files. Coalesce successive edits while
    // writing so an older asynchronous completion cannot win the race.
    if !self.writable || self.saving.replace(true) {
      return;
    }
    let this = Rc::clone(self);
    glib::MainContext::default().spawn_local(async move {
      loop {
        let snapshot = this.values.get();
        let path = this.path.clone();
        let result = gio::spawn_blocking(move || snapshot.save(&path)).await;
        let failed = !matches!(result, Ok(Ok(())));
        if let Ok(Err(error)) = result {
          eprintln!("无法保存偏好设置：{error}");
        }
        this.save_failed.set(failed);
        if let Some(label) = this.error.upgrade() {
          label.set_visible(failed);
        }
        if this.values.get() == snapshot {
          break;
        }
      }
      this.saving.set(false);
    });
  }

  fn toggle(self: &Rc<Self>, title: &str, field: fn(&mut Values) -> &mut bool) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder()
      .use_markup(false)
      .title(title)
      .active(*field(&mut self.values.get()))
      .build();
    let prefs = Rc::clone(self);
    row.connect_active_notify(move |row| {
      prefs.change(|values| *field(values) = row.is_active());
    });
    row
  }

  pub fn page(self: &Rc<Self>) -> adw::PreferencesPage {
    let values = self.values.get();
    let page = adw::PreferencesPage::new();
    page.set_title("常规");
    page.set_icon_name(Some("preferences-system-symbolic"));
    let appearance = adw::PreferencesGroup::new();
    appearance.set_title("外观");
    let theme = adw::ComboRow::builder()
      .use_markup(false)
      .title("配色")
      .model(&gtk::StringList::new(&["跟随系统", "浅色", "深色"]))
      .selected(values.theme as u32)
      .build();
    let prefs = Rc::clone(self);
    theme.connect_selected_notify(move |row| {
      prefs.change(|values| {
        values.theme = match row.selected() {
          1 => Theme::Light,
          2 => Theme::Dark,
          _ => Theme::System,
        }
      });
    });
    appearance.add(&theme);
    let overlay = if self.overlay.upgrade().is_some() {
      self.toggle("显示悬浮球", |values| &mut values.show_overlay)
    } else {
      adw::SwitchRow::builder()
        .title("显示悬浮球")
        .subtitle("当前桌面不支持")
        .sensitive(false)
        .build()
    };
    appearance.add(&overlay);
    page.add(&appearance);

    let writing = adw::PreferencesGroup::new();
    writing.set_title("编辑器");
    let scale = adw::SpinRow::with_range(80.0, 200.0, 10.0);
    scale.set_title("正文缩放 (%)");
    scale.set_value(f64::from(values.text_scale));
    let prefs = Rc::clone(self);
    scale.connect_value_notify(move |row| {
      prefs.change(|values| values.text_scale = row.value().round() as u16);
    });
    writing.add(&scale);
    writing.add(&self.toggle("写作窗口等宽字体", |values| {
      &mut values.writer_monospace
    }));
    writing.add(&self.toggle("速记等宽字体", |values| &mut values.capture_monospace));
    let delay = adw::SpinRow::with_range(0.3, 5.0, 0.1);
    delay.set_title("自动保存延迟（秒）");
    delay.set_digits(1);
    delay.set_value(values.autosave_ms as f64 / 1000.0);
    let prefs = Rc::clone(self);
    delay.connect_value_notify(move |row| {
      prefs.change(|values| values.autosave_ms = (row.value() * 1000.0).round() as u64);
    });
    writing.add(&delay);
    let error = gtk::Label::new(Some(if self.writable {
      "无法保存设置，仅本次生效"
    } else {
      "无法读取设置，仅本次生效"
    }));
    error.add_css_class("error");
    error.set_visible(!self.writable || self.save_failed.get());
    error.set_tooltip_text(Some(&self.path.to_string_lossy()));
    self.error.set(Some(&error));
    writing.add(&error);
    page.add(&writing);
    page
  }
}
