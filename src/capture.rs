use super::*;
use serde_yaml::Value;
use std::collections::BTreeMap;
use workspace::Attachment;

type Fields = BTreeMap<String, Value>;

#[derive(Default)]
pub(super) struct Session {
  current: RefCell<Option<storage::Document>>,
  previous: RefCell<Option<PathBuf>>,
  document_id: Rc<Cell<u64>>,
  loading: Cell<bool>,
  locked: Cell<bool>,
  auto_title: Cell<bool>,
  revision: Cell<u64>,
  saved: Cell<u64>,
  saving: Cell<bool>,
  timer: RefCell<Option<glib::SourceId>>,
}

pub(super) struct Capture {
  pub state: Rc<EditorState>,
  pub window: adw::ApplicationWindow,
  pub columns: adw::OverlaySplitView,
  pub view: TextView,
  pub hint: Label,
  pub entries: Rc<RefCell<BTreeMap<String, CaptureField>>>,
  pub raw: RefCell<Fields>,
  pub grid: gtk::Grid,
  pub materials: RefCell<Vec<Attachment>>,
  pub pending: Rc<RefCell<Vec<Attachment>>>,
  pub stack: gtk::Stack,
  pub preview: preview::WebPreview,
  pub preview_button: Button,
  pub new_button: Button,
  pub previous_button: Button,
  pub convert_button: Button,
  pub yaml_button: Button,
  pub reset_button: Button,
  pub feedback: CapturePushUi,
  pub session: Session,
}

fn post_collection(config: &project_config::ProjectConfig) -> Option<&str> {
  let mut candidates = config.collections.iter().filter(|(key, rule)| {
    matches!(key.as_str(), "posts" | "post" | "article" | "articles")
      || rule.identify.source_prefix.as_deref() == Some("_posts")
      || rule.create.directory == "_posts"
  });
  let (name, _) = candidates.next()?;
  candidates.next().is_none().then_some(name)
}

impl Capture {
  pub fn path(&self) -> Option<PathBuf> {
    self
      .session
      .current
      .borrow()
      .as_ref()
      .map(|doc| doc.path.clone())
  }

  fn dirty(&self) -> bool {
    self.session.revision.get() != self.session.saved.get()
  }

  pub fn in_use(&self) -> bool {
    self.window.is_visible()
      || self.session.locked.get()
      || self.session.saving.get()
      || self.dirty()
  }

  pub fn set_locked(&self, locked: bool) {
    self.session.locked.set(locked);
    self.view.set_editable(!locked);
    for button in [
      &self.new_button,
      &self.previous_button,
      &self.convert_button,
      &self.yaml_button,
      &self.reset_button,
      &self.feedback.button,
    ] {
      button.set_sensitive(!locked);
    }
    for field in self.entries.borrow().values() {
      match field {
        CaptureField::Text(row) => row.set_sensitive(!locked),
        CaptureField::Toggle(row) => row.set_sensitive(!locked),
      }
    }
  }

  fn status(&self, text: &str) {
    self.feedback.details.set_visible(false);
    self.feedback.details_container.set_visible(false);
    self.feedback.status.set_text(text);
  }

  pub fn error(&self, label: &str, detail: &str) {
    self.feedback.status.set_text(label);
    self.feedback.details_text.set_subtitle(detail);
    self.feedback.details.set_visible(true);
    self.feedback.details_container.set_visible(true);
  }

  fn body(&self) -> String {
    let buffer = self.view.buffer();
    buffer
      .text(&buffer.start_iter(), &buffer.end_iter(), true)
      .to_string()
  }

  fn fields(&self) -> Fields {
    let entries = self.entries.borrow();
    let mut fields = self.raw.borrow().clone();
    for (key, entry) in entries.iter() {
      match entry {
        CaptureField::Text(row) => {
          let text = row.text();
          if fields
            .get(key)
            .is_some_and(|v| creation_field_text(key, v) == text.as_str())
          {
            continue;
          }
          if text.trim().is_empty() {
            fields.remove(key);
          } else {
            fields.insert(key.clone(), form_field_value(key, &text));
          }
        }
        CaptureField::Toggle(row) => {
          if fields.get(key).is_some_and(explo::js_truthy) != row.is_active() {
            fields.insert(key.clone(), Value::Bool(row.is_active()));
          }
        }
      }
    }
    fields
  }

  fn set_fields(&self, fields: Fields, auto_title: bool) {
    self.session.loading.set(true);
    for (key, entry) in self.entries.borrow().iter() {
      let value = fields.get(key);
      match entry {
        CaptureField::Text(row) => row.set_text(
          &value
            .map(|v| creation_field_text(key, v))
            .unwrap_or_default(),
        ),
        CaptureField::Toggle(row) => row.set_active(value.is_some_and(explo::js_truthy)),
      }
    }
    *self.raw.borrow_mut() = fields;
    self.session.auto_title.set(auto_title);
    self.session.loading.set(false);
  }

  fn defaults(&self) -> Fields {
    let mut fields = self
      .state
      .project_config
      .as_ref()
      .and_then(|config| config.collections.get(&config.capture.default_collection))
      .map(|rule| rule.create.form_defaults())
      .unwrap_or_default();
    fields
      .entry("title".into())
      .or_insert_with(|| Value::String(draft_title(&self.body()).unwrap_or_else(|| "速记".into())));
    fields
  }

  fn edit(&self) {
    if self.columns.is_collapsed() {
      self.columns.set_show_sidebar(false);
    }
    self.stack.set_visible_child_name("edit");
    self.preview_button.set_label("预览");
    self.view.grab_focus();
  }

  fn stop_timer(&self) {
    if let Some(timer) = self.session.timer.take()
      && let Some(source) = glib::MainContext::default().find_source_by_id(&timer)
    {
      source.destroy();
    }
  }

  fn select(&self, doc: Option<storage::Document>, materials: Vec<Attachment>) {
    self.stop_timer();
    let s = &self.session;
    s.document_id.set(s.document_id.get().wrapping_add(1));
    s.loading.set(true);
    let (fields, body) = match &doc {
      Some(document) if self.state.project_config.is_some() => {
        let Some((fields, body)) = split_capture_frontmatter(&document.text) else {
          s.loading.set(false);
          self.error("无法打开速记", "请检查文档开头的 YAML");
          return;
        };
        (Some(fields), body)
      }
      Some(document) => (None, document.text.as_str()),
      None => (None, ""),
    };
    let buffer = self.view.buffer();
    buffer.set_text(body);
    self.hint.set_visible(body.is_empty());
    buffer.place_cursor(&buffer.end_iter());
    let defaults = fields.unwrap_or_else(|| self.defaults());
    let auto = doc.is_none() && defaults.get("title").and_then(Value::as_str) == Some("速记");
    self.set_fields(defaults, auto);
    if let Some(path) = self.path()
      && doc.as_ref().is_none_or(|next| next.path != path)
    {
      *s.previous.borrow_mut() = Some(path);
    }
    *s.current.borrow_mut() = doc;
    s.revision.set(0);
    s.saved.set(0);
    self.pending.borrow_mut().clear();
    refresh_capture_materials(&self.grid, &materials);
    *self.materials.borrow_mut() = materials;
    self.status("");
    self.edit();
  }

  pub fn reset(&self) {
    self.select(None, Vec::new());
  }

  pub fn forget(&self, path: &std::path::Path) {
    if self.path().as_deref() == Some(path) {
      self.reset();
    }
    if self.session.previous.borrow().as_deref() == Some(path) {
      self.session.previous.take();
    }
    if read_capture_resume(&self.state.data_dir).is_some_and(|(saved, _)| saved == path) {
      clear_capture_resume(&self.state.data_dir);
    }
    if read_capture_last(&self.state.data_dir).as_deref() == Some(path) {
      let _ = std::fs::remove_file(capture_last_path(&self.state.data_dir));
    }
  }

  fn changed(self: &Rc<Self>) {
    let s = &self.session;
    if s.loading.get() {
      return;
    }
    s.revision.set(s.revision.get().wrapping_add(1));
    self.stop_timer();
    self.status("未保存");
    let weak = Rc::downgrade(self);
    *s.timer.borrow_mut() = Some(glib::timeout_add_local_once(
      self.state.preferences.autosave_delay(),
      move || {
        if let Some(this) = weak.upgrade() {
          this.session.timer.take();
          this.save_local();
        }
      },
    ));
  }

  fn save_local(self: &Rc<Self>) {
    if self.session.locked.get() || !self.dirty() {
      return;
    }
    let this = Rc::clone(self);
    glib::MainContext::default().spawn_local(async move {
      if let Err(error) = this.flush().await {
        this.error("保存失败", &error);
      }
    });
  }

  fn prepare(&self) -> Result<project_config::CreateDocument, String> {
    let config = self.state.project_config.as_ref().ok_or("需要项目配置")?;
    let name = &config.capture.default_collection;
    let rule = config.collections.get(name).ok_or("未配置速记栏目")?;
    let mut doc = rule
      .create
      .document_from_form(name, self.fields())
      .map_err(|e| e.to_string())?;
    if let Some(current) = self.session.current.borrow().as_ref() {
      doc.path = current.path.clone();
      if let Some(directory) = workspace::attachment_directory(config, &current.path, &current.text)
      {
        doc.attachments_directory = directory;
      }
    }
    Ok(doc)
  }

  async fn flush(&self) -> Result<(), String> {
    let s = &self.session;
    while s.saving.get() {
      glib::timeout_future(Duration::from_millis(12)).await;
    }
    if !self.dirty() {
      return Ok(());
    }
    let body = self.body();
    if body.trim().is_empty() && self.path().is_none() {
      if self.pending.borrow().is_empty() && self.fields() == self.defaults() {
        s.saved.set(s.revision.get());
        self.status("");
        return Ok(());
      }
      return Err("先写内容".into());
    }
    let revision = s.revision.get();
    let baseline = s.current.borrow().as_ref().map(|doc| doc.text.clone());
    let (project, path, text) = if let Some(config) = &self.state.project_config {
      let doc = self.prepare()?;
      if !doc.missing_required_fields.is_empty() {
        let missing = doc
          .missing_required_fields
          .iter()
          .map(|key| metadata_field_label(key, false))
          .collect::<Vec<_>>();
        return Err(format!("请填写{}", missing.join("、")));
      }
      let text = writer_text_with_baseline(Some(&doc.frontmatter), &body, baseline.as_deref());
      (Some(config.project_root.clone()), doc.path, text)
    } else {
      (None, self.path().unwrap_or_else(storage::new_path), body)
    };
    let attachments = self.pending.borrow().clone();
    if baseline.as_deref() == Some(&text) && attachments.is_empty() {
      s.saved.set(revision);
      self.status("已保存");
      return Ok(());
    }
    let count = attachments.len();
    let request =
      workspace::SaveRequest::new(project, path.clone(), baseline, text.clone(), attachments);
    s.saving.set(true);
    self.status("保存中");
    let creating = request.project.is_some() && request.baseline.is_none();
    let result = run_workspace(&self.state, move |session| {
      if creating {
        session.create_request(request)
      } else {
        session.save_request(request)
      }
    })
    .await;
    s.saving.set(false);
    result?;
    if creating {
      refresh_open_manager(&self.state);
    }
    write_capture_resume(&self.state.data_dir, &path, &text);
    if self.path().is_none()
      && let Some(last) = read_capture_last(&self.state.data_dir)
      && last != path
    {
      *s.previous.borrow_mut() = Some(last);
    }
    write_capture_last(&self.state.data_dir, &path);
    *s.current.borrow_mut() = Some(storage::Document { path, text });
    self
      .materials
      .borrow_mut()
      .extend(self.pending.borrow_mut().drain(..count));
    s.saved.set(revision);
    if !self.dirty() {
      self.status("已保存");
    }
    Ok(())
  }

  fn attach(self: &Rc<Self>, item: Attachment) -> bool {
    if self.session.locked.get() && !self.view.is_editable() {
      return false;
    }
    if self.session.auto_title.get()
      && draft_title(&self.body()).is_none()
      && self.path().is_none()
      && self.pending.borrow().is_empty()
    {
      if let Some(entry) = self
        .entries
        .borrow()
        .get("title")
        .and_then(CaptureField::text_entry)
      {
        self.session.loading.set(true);
        let stamp = glib::DateTime::now_local()
          .and_then(|t| t.format("%H%M%S"))
          .map(|s| s.to_string())
          .unwrap_or_default();
        entry.set_text(&format!("速记 {stamp}"));
        self.session.loading.set(false);
      }
    }
    let doc = match self.prepare() {
      Ok(doc) => doc,
      Err(error) => {
        self.error("无法添加材料", &error);
        return false;
      }
    };
    let buffer = self.view.buffer();
    let link = materials::insert(
      &buffer,
      &doc.path,
      &doc.attachments_directory,
      item,
      &self.materials.borrow(),
      &mut self.pending.borrow_mut(),
    );
    let Some(link) = link else { return false };
    materials::insert_link(&buffer, &link);
    self.stop_timer();
    self.save_local();
    let items = self.materials.borrow();
    let pending = self.pending.borrow();
    refresh_capture_materials(
      &self.grid,
      &items
        .iter()
        .chain(pending.iter())
        .cloned()
        .collect::<Vec<_>>(),
    );
    true
  }

  fn toggle_preview(&self) {
    if self.stack.visible_child_name().as_deref() == Some("preview") {
      self.edit();
      return;
    }
    let path = self
      .path()
      .or_else(|| self.prepare().ok().map(|doc| doc.path))
      .unwrap_or_default();
    match materials::render(
      &self.preview,
      &self.body(),
      &path,
      self
        .materials
        .borrow()
        .iter()
        .chain(self.pending.borrow().iter()),
    ) {
      Ok(()) => {
        if self.columns.is_collapsed() {
          self.columns.set_show_sidebar(false);
        }
        self.stack.set_visible_child_name("preview");
        self.preview_button.set_label("编辑");
      }
      Err(error) => self.error("预览失败", &error.to_string()),
    }
  }

  fn navigate(self: &Rc<Self>, previous: Option<PathBuf>) {
    if self.session.locked.get() {
      return;
    }
    self.stop_timer();
    self.set_locked(true);
    let this = Rc::clone(self);
    glib::MainContext::default().spawn_local(async move {
      if let Err(error) = this.flush().await {
        this.error("保存失败", &error);
      } else if let Some(path) = previous {
        let result = run_workspace(&this.state, move |session| {
          let doc = session.read(&path)?;
          let images = session.document_attachments(&path, &doc.text)?;
          Ok((doc, images))
        })
        .await;
        match result {
          Ok((doc, images)) => this.select(Some(doc), images),
          Err(error) => this.error("打开失败", &error),
        }
      } else {
        clear_capture_resume(&this.state.data_dir);
        this.reset();
      }
      this.set_locked(false);
      this.view.grab_focus();
    });
  }

  fn push(self: &Rc<Self>) {
    if self.session.locked.get() || self.state.project_config.is_none() {
      return;
    }
    if self.body().trim().is_empty() {
      self.status("先写内容");
      return;
    }
    if !self.feedback.begin() {
      return;
    }
    self.set_locked(true);
    self.stop_timer();
    let this = Rc::clone(self);
    glib::MainContext::default().spawn_local(async move {
      match this.flush().await {
        Ok(()) => {
          let current = this.session.current.borrow().clone();
          if let Some(doc) = current {
            // Push only the captured version. Later input remains a local edit.
            this.view.set_editable(true);
            push_capture_document(&this.state, doc.path, doc.text, this.feedback.clone()).await;
            if this.dirty() {
              this.stop_timer();
              let failure = this.feedback.details_container.is_visible().then(|| {
                (
                  this.feedback.status.text(),
                  this.feedback.details_text.subtitle().unwrap_or_default(),
                )
              });
              match this.flush().await {
                Err(detail) => this.error("保存失败", &detail),
                Ok(()) => {
                  if let Some((label, detail)) = failure {
                    this.error(&label, &detail);
                  } else {
                    this.status("新改动仅保存在本地");
                  }
                }
              }
            }
          } else {
            this
              .feedback
              .finish("保存失败", Some("请先保存当前速记"), false);
          }
        }
        Err(error) => this.feedback.finish("保存失败", Some(&error), false),
      }
      this.set_locked(false);
      if this.dirty() && this.session.timer.borrow().is_none() && !this.window.is_visible() {
        this.save_local();
      }
    });
  }

  pub fn begin_conversion(&self) -> bool {
    if self.session.locked.get() {
      return false;
    }
    if self.body().trim().is_empty() {
      self.status("先写内容");
      return false;
    }
    self.stop_timer();
    self.set_locked(true);
    true
  }

  pub async fn conversion_source(&self) -> Result<storage::Document, String> {
    self.flush().await?;
    self
      .session
      .current
      .borrow()
      .clone()
      .ok_or_else(|| "速记尚未保存".to_owned())
  }

  fn yaml(self: &Rc<Self>) {
    let dialog = adw::Dialog::builder()
      .title("编辑 YAML")
      .content_width(480)
      .content_height(420)
      .build();
    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    let cancel = Button::with_label("取消");
    let apply = Button::with_label("应用");
    apply.add_css_class("suggested-action");
    header.pack_start(&cancel);
    header.pack_end(&apply);
    toolbar.add_top_bar(&header);
    let editor = TextView::builder()
      .monospace(true)
      .vexpand(true)
      .left_margin(16)
      .right_margin(16)
      .top_margin(12)
      .bottom_margin(12)
      .build();
    let fields = self.fields();
    let Ok(text) = serde_yaml::to_string(&fields) else {
      return;
    };
    editor.buffer().set_text(&text);
    toolbar.set_content(Some(&ScrolledWindow::builder().child(&editor).build()));
    let error = Label::new(None);
    error.set_visible(false);
    error.add_css_class("error");
    error.set_wrap(true);
    error.set_margin_bottom(12);
    toolbar.add_bottom_bar(&error);
    dialog.set_child(Some(&toolbar));
    dialog.set_focus(Some(&editor));
    let weak = dialog.downgrade();
    cancel.connect_clicked(move |_| {
      if let Some(dialog) = weak.upgrade() {
        dialog.close();
      }
    });
    let weak = dialog.downgrade();
    let this = Rc::clone(self);
    apply.connect_clicked(move |_| {
      let buffer = editor.buffer();
      let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
      match serde_yaml::from_str::<Fields>(&text) {
        Ok(values) => {
          if values != fields {
            let auto = this.session.auto_title.get() && fields.get("title") == values.get("title");
            this.set_fields(values, auto);
            this.changed();
          }
          if let Some(dialog) = weak.upgrade() {
            dialog.close();
          }
        }
        Err(e) => {
          error.set_text(
            &e.location()
              .map(|l| format!("请检查第 {} 行", l.line()))
              .unwrap_or_else(|| "请检查 YAML 格式".into()),
          );
          error.set_visible(true);
        }
      }
    });
    dialog.present(Some(&self.window));
  }

  pub fn connect(self: &Rc<Self>, writer: &ManagedWriter) {
    self.reset();
    let weak = Rc::downgrade(self);
    materials::connect(
      &self.view,
      &self.feedback.status,
      Rc::clone(&self.session.document_id),
      true,
      move |item| weak.upgrade().is_some_and(|this| this.attach(item)),
    );
    let weak = Rc::downgrade(self);
    self.view.buffer().connect_changed(move |buffer| {
      let Some(this) = weak.upgrade() else { return };
      this.hint.set_visible(buffer.char_count() == 0);
      if this.session.loading.get() {
        return;
      }
      if this.session.auto_title.get()
        && let Some(title) = draft_title(&this.body())
          .or_else(|| (buffer.char_count() == 0).then(|| "速记".to_owned()))
        && let Some(row) = this
          .entries
          .borrow()
          .get("title")
          .and_then(CaptureField::text_entry)
        && row.text().as_str() != title
      {
        this.session.loading.set(true);
        row.set_text(&title);
        this.session.loading.set(false);
      }
      this.changed();
    });
    for (name, field) in self.entries.borrow().iter() {
      let weak = Rc::downgrade(self);
      let title = name == "title";
      match field {
        CaptureField::Text(row) => row.connect_changed(move |_| {
          if let Some(this) = weak.upgrade()
            && !this.session.loading.get()
          {
            if title {
              this.session.auto_title.set(false);
            }
            this.changed();
          }
        }),
        CaptureField::Toggle(row) => row.connect_active_notify(move |_| {
          if let Some(this) = weak.upgrade() {
            this.changed();
          }
        }),
      };
    }
    let weak = Rc::downgrade(self);
    self.preview_button.connect_clicked(move |_| {
      if let Some(this) = weak.upgrade() {
        this.toggle_preview();
      }
    });
    let weak = Rc::downgrade(self);
    self.yaml_button.connect_clicked(move |_| {
      if let Some(this) = weak.upgrade() {
        this.yaml();
      }
    });
    let weak = Rc::downgrade(self);
    self.reset_button.connect_clicked(move |_| {
      if let Some(this) = weak.upgrade() {
        this.set_fields(this.defaults(), true);
        this.changed();
      }
    });
    let weak = Rc::downgrade(self);
    self.new_button.connect_clicked(move |_| {
      if let Some(this) = weak.upgrade() {
        this.navigate(None);
      }
    });
    let weak = Rc::downgrade(self);
    self.previous_button.connect_clicked(move |_| {
      if let Some(this) = weak.upgrade() {
        let dir = &this.state.data_dir;
        let path = read_capture_resume(dir)
          .map(|(path, _)| path)
          .or_else(|| read_capture_last(dir))
          .filter(|path| Some(path) != this.path().as_ref())
          .or_else(|| this.session.previous.borrow().clone());
        match path {
          Some(path) if this.path().as_ref() != Some(&path) => this.navigate(Some(path)),
          _ => this.status("没有上一篇"),
        }
      }
    });
    let weak = Rc::downgrade(self);
    self.feedback.button.connect_clicked(move |_| {
      if let Some(this) = weak.upgrade() {
        this.push();
      }
    });
    let target = self.state.project_config.as_ref().and_then(post_collection);
    self.convert_button.set_visible(target.is_some());
    if self
      .state
      .project_config
      .as_ref()
      .is_some_and(|config| Some(config.capture.default_collection.as_str()) == target)
    {
      self.convert_button.set_label("打开文章");
    }
    if let Some(target) = target {
      let target = target.to_owned();
      let writer = writer.clone();
      self.convert_button.connect_clicked(move |_| {
        conversion::start(&writer, &target, true);
      });
    }
    let weak = Rc::downgrade(self);
    self.window.connect_visible_notify(move |win| {
      let Some(this) = weak.upgrade() else { return };
      if win.is_visible() {
        this.edit();
        if this.session.locked.get() || this.session.saving.get() || this.dirty() {
          return;
        }
        if let Some((path, _)) = read_capture_resume(&this.state.data_dir) {
          this.navigate(Some(path));
        } else {
          this.reset();
        }
      } else {
        this.stop_timer();
        this.save_local();
      }
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(self);
    keys.connect_key_pressed(move |_, key, _, state| {
      let Some(this) = weak.upgrade() else {
        return glib::Propagation::Proceed;
      };
      if this.window.visible_dialog().is_some() {
        return glib::Propagation::Proceed;
      }
      let ctrl =
        state & gtk::accelerator_get_default_mod_mask() == gtk::gdk::ModifierType::CONTROL_MASK;
      match key {
        gtk::gdk::Key::F9 if this.columns.is_collapsed() => {
          this.columns.set_show_sidebar(!this.columns.shows_sidebar());
        }
        gtk::gdk::Key::Escape => this.window.set_visible(false),
        gtk::gdk::Key::w if ctrl => this.window.set_visible(false),
        gtk::gdk::Key::s if ctrl => {
          if this.feedback.button.is_visible() {
            this.push();
          } else {
            this.save_local();
          }
        }
        gtk::gdk::Key::n if ctrl => this.navigate(None),
        _ => return glib::Propagation::Proceed,
      }
      glib::Propagation::Stop
    });
    self.window.add_controller(keys);
  }
}
