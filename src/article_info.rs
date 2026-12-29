use super::{EditorState, explo, management, refresh_writer_info, run_workspace, save_document};
use adw::prelude::*;
use gtk::{Button, Label, Orientation, glib};
use serde_yaml::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

type Fields = BTreeMap<String, Value>;

fn term_label(value: &Value) -> Option<String> {
  match value {
    Value::String(text) => Some(text.clone()),
    Value::Number(number) => Some(number.to_string()),
    Value::Bool(flag) => Some(flag.to_string()),
    Value::Sequence(items) => Some(
      items
        .iter()
        .map(term_label)
        .collect::<Option<Vec<_>>>()?
        .join(" / "),
    ),
    _ => None,
  }
}

fn split_names(text: &str) -> impl Iterator<Item = &str> {
  text
    .split([',', '，'])
    .map(str::trim)
    .filter(|name| !name.is_empty())
}

fn original_terms(value: Option<&Value>) -> Vec<Value> {
  match value {
    None | Some(Value::Null) => Vec::new(),
    Some(Value::Sequence(items)) => items.clone(),
    Some(Value::String(text)) => split_names(text)
      .map(|term| Value::String(term.into()))
      .collect(),
    Some(value) => vec![value.clone()],
  }
}

fn update_terms(fields: &mut Fields, key: &str, selected: Vec<Value>) {
  let previous = fields.get(key);
  if original_terms(previous) == selected {
    return;
  }
  if selected.is_empty() {
    fields.remove(key);
    return;
  }
  // Keep legacy scalar fields scalar, and preserve nested category paths verbatim.
  let single = selected.len() == 1
    && !matches!(previous, Some(Value::Sequence(_)))
    && (previous.is_some() || matches!(key, "categories" | "category"))
    && !selected[0]
      .as_str()
      .is_some_and(|name| name.contains([',', '，']));
  let value = if single {
    selected[0].clone()
  } else {
    Value::Sequence(selected)
  };
  fields.insert(key.to_owned(), value);
}

fn flag(fields: &Fields, path: &Path, key: &str) -> bool {
  match (key, fields.get(key)) {
    ("draft", None) => path.starts_with("_drafts"),
    ("draft", Some(value)) => value.as_bool().unwrap_or(false),
    (_, value) => value.is_some_and(explo::js_truthy),
  }
}

pub fn refresh(row: &adw::ActionRow, state: &EditorState) {
  let baseline = state.baseline.borrow();
  let fields = state.writer_frontmatter.borrow();
  row.set_visible(state.project_config.is_some() && baseline.is_some());
  let invalid = fields.is_none()
    && baseline
      .as_ref()
      .is_some_and(|text| text.starts_with("---\n") || text.starts_with("---\r\n"));
  row.set_sensitive(!invalid);
  let path = state.path.borrow();
  let empty = Fields::new();
  let fields = fields.as_ref().unwrap_or(&empty);
  let summary = if invalid {
    "请检查文档开头的 YAML"
  } else if flag(fields, &path, "draft") {
    "草稿"
  } else if flag(fields, &path, "hidden") {
    "已隐藏"
  } else if flag(fields, &path, "pinned") {
    "已置顶"
  } else {
    "分类、标签和可见性"
  };
  row.set_subtitle(summary);
}

struct Picker {
  key: &'static str,
  input: adw::EntryRow,
  options: gtk::FlowBox,
  choices: RefCell<Vec<(Value, gtk::ToggleButton)>>,
  suggestions: RefCell<BTreeSet<String>>,
}

impl Picker {
  fn new(parent: &gtk::Box, key: &'static str, title: &str, value: Option<&Value>) -> Rc<Self> {
    let group = adw::PreferencesGroup::new();
    let input = adw::EntryRow::builder()
      .use_markup(false)
      .title(title)
      .build();
    let add = Button::from_icon_name("list-add-symbolic");
    add.set_valign(gtk::Align::Center);
    add.add_css_class("flat");
    add.set_tooltip_text(Some(&format!("添加{title}")));
    add.set_sensitive(false);
    input.add_suffix(&add);
    group.add(&input);
    let options = gtk::FlowBox::builder()
      .selection_mode(gtk::SelectionMode::None)
      .min_children_per_line(1)
      .max_children_per_line(6)
      .column_spacing(3)
      .row_spacing(3)
      .build();
    let section = gtk::Box::new(Orientation::Vertical, 6);
    section.append(&group);
    section.append(&options);
    parent.append(&section);
    let picker = Rc::new(Self {
      key,
      input,
      options,
      choices: RefCell::new(Vec::new()),
      suggestions: RefCell::new(BTreeSet::new()),
    });
    for term in original_terms(value) {
      picker.add_choice(term, true);
    }
    let weak = Rc::downgrade(&picker);
    let add_ref = add.downgrade();
    picker.input.connect_changed(move |row| {
      if let Some(add) = add_ref.upgrade() {
        add.set_sensitive(split_names(&row.text()).next().is_some());
      }
      if let Some(picker) = weak.upgrade() {
        picker.filter();
      }
    });
    let weak = Rc::downgrade(&picker);
    picker.input.connect_entry_activated(move |_| {
      if let Some(picker) = weak.upgrade() {
        picker.add_input();
      }
    });
    let weak = Rc::downgrade(&picker);
    add.connect_clicked(move |_| {
      if let Some(picker) = weak.upgrade() {
        picker.add_input();
        picker.input.grab_focus();
      }
    });
    picker
  }

  fn add_choice(&self, value: Value, active: bool) {
    let button = gtk::ToggleButton::new();
    let name = term_label(&value).unwrap_or_else(|| {
      button.set_sensitive(false);
      "自定义项".into()
    });
    self.suggestions.borrow_mut().remove(&name);
    let label = Label::new(Some(&name));
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(20);
    let content = gtk::Box::new(Orientation::Horizontal, 4);
    let check = gtk::Image::from_icon_name("object-select-symbolic");
    check.set_visible(active);
    content.append(&check);
    content.append(&label);
    button.set_child(Some(&content));
    button.set_tooltip_text(Some(&name));
    button.set_active(active);
    let input = self.input.downgrade();
    button.connect_toggled(move |button| {
      check.set_visible(button.is_active());
      if button.is_active()
        && let Some(input) = input.upgrade()
      {
        input.set_text("");
      }
    });
    self.options.append(&button);
    self.choices.borrow_mut().push((value, button));
  }

  fn add_input(&self) {
    let text = self.input.text();
    self.input.set_text("");
    for name in split_names(&text) {
      let existing = self
        .choices
        .borrow()
        .iter()
        .find(|(value, _)| term_label(value).as_deref() == Some(name))
        .map(|(_, button)| button.clone());
      if let Some(button) = existing {
        button.set_active(true);
      } else {
        self.add_choice(Value::String(name.into()), true);
      }
    }
    self.filter();
  }

  fn suggest(&self, names: &BTreeSet<String>) {
    let existing = self
      .choices
      .borrow()
      .iter()
      .filter_map(|(value, _)| term_label(value))
      .collect::<BTreeSet<_>>();
    *self.suggestions.borrow_mut() = names.difference(&existing).cloned().collect();
    self.filter();
  }

  fn filter(&self) {
    let query = self.input.text().trim().to_lowercase();
    let mut remaining = 6;
    for (value, button) in self.choices.borrow().iter() {
      let show = button.is_active()
        || (remaining > 0
          && term_label(value).is_some_and(|name| name.to_lowercase().contains(&query)));
      if show && !button.is_active() {
        remaining -= 1;
      }
      if let Some(child) = button.parent() {
        child.set_visible(show);
      }
    }
    // Keep large project vocabularies as data until an option is displayed.
    let matches = self
      .suggestions
      .borrow()
      .iter()
      .filter(|name| name.to_lowercase().contains(&query))
      .take(remaining)
      .cloned()
      .collect::<Vec<_>>();
    for name in matches {
      self.add_choice(Value::String(name), false);
    }
  }

  fn apply(&self, fields: &mut Fields) {
    self.add_input();
    let selected = self
      .choices
      .borrow()
      .iter()
      .filter(|(_, button)| button.is_active())
      .map(|(value, _)| value.clone())
      .collect();
    update_terms(fields, self.key, selected);
  }
}

pub fn show(
  parent: &adw::ApplicationWindow,
  state: &Rc<EditorState>,
  buffer: &gtk::TextBuffer,
  status: &Label,
) {
  let original = state
    .writer_frontmatter
    .borrow()
    .clone()
    .unwrap_or_default();
  let path = state.path.borrow().clone();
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
  let content = gtk::Box::new(Orientation::Vertical, 18);
  content.set_margin_top(18);
  content.set_margin_bottom(18);
  content.set_margin_start(18);
  content.set_margin_end(18);
  let mut pickers = Vec::new();
  for (plural, singular, title) in [("categories", "category", "分类"), ("tags", "tag", "标签")]
  {
    if original.contains_key(plural) || !original.contains_key(singular) {
      pickers.push(Picker::new(&content, plural, title, original.get(plural)));
    }
    if let Some(value) = original.get(singular) {
      let label = if original.contains_key(plural) {
        format!("{title} ({singular})")
      } else {
        title.to_owned()
      };
      pickers.push(Picker::new(&content, singular, &label, Some(value)));
    }
  }
  let options = adw::PreferencesGroup::new();
  let switches = [
    ("draft", "草稿"),
    ("hidden", "从列表隐藏"),
    ("pinned", "置顶"),
  ]
  .map(|(key, label)| {
    let active = flag(&original, &path, key);
    let row = adw::SwitchRow::builder()
      .use_markup(false)
      .title(label)
      .active(active)
      .build();
    options.add(&row);
    (key, active, row)
  });
  content.append(&options);
  let scroll = gtk::ScrolledWindow::builder()
    .hscrollbar_policy(gtk::PolicyType::Never)
    .child(&content)
    .build();
  toolbar.set_content(Some(&scroll));
  let dialog = adw::Dialog::builder()
    .title("分类与发布")
    .content_width(460)
    .content_height(540)
    .child(&toolbar)
    .focus_widget(&pickers[0].input)
    .build();
  let weak = dialog.downgrade();
  cancel.connect_clicked(move |_| {
    if let Some(dialog) = weak.upgrade() {
      dialog.close();
    }
  });
  let targets = pickers.iter().map(Rc::downgrade).collect::<Vec<_>>();
  let source = Rc::clone(state);
  glib::MainContext::default().spawn_local(async move {
    let result = run_workspace(&source, |session| {
      let mut categories = BTreeSet::new();
      let mut tags = BTreeSet::new();
      for entry in session.catalog()?.notes {
        if let Ok(document) = session.read(&entry.path) {
          let (names, labels) = management::metadata_terms(&document.text);
          categories.extend(names);
          tags.extend(labels);
        }
      }
      Ok((categories, tags))
    })
    .await;
    if let Ok((categories, tags)) = result {
      for picker in targets.iter().filter_map(|target| target.upgrade()) {
        picker.suggest(if picker.key.starts_with("cat") {
          &categories
        } else {
          &tags
        });
      }
    }
  });
  let state = Rc::clone(state);
  let buffer = buffer.clone();
  let status = status.clone();
  let weak = dialog.downgrade();
  apply.connect_clicked(move |_| {
    let Some(dialog) = weak.upgrade() else { return };
    dialog.close();
    if path != *state.path.borrow() {
      status.set_text("文档已切换，未应用");
      return;
    }
    let mut fields = original.clone();
    for picker in &pickers {
      picker.apply(&mut fields);
    }
    for (key, was_active, row) in &switches {
      if row.is_active() != *was_active {
        fields.insert((*key).into(), Value::Bool(row.is_active()));
      }
    }
    if fields != original {
      *state.writer_frontmatter.borrow_mut() = Some(fields);
      state
        .edit_version
        .set(state.edit_version.get().wrapping_add(1));
      refresh_writer_info(&state);
      save_document(&state, &buffer, &status, |_| {});
    }
  });
  dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn changing_terms_keeps_original_shapes_and_unrelated_fields() {
    let mut fields: Fields = serde_yaml::from_str(
      "category: [[编程, Rust], 桌面]\ntags: 'GUI，Linux'\npermalink: /a/\ncustom: { x: 1 }",
    )
    .unwrap();
    let original = fields.clone();
    for key in ["category", "tags", "categories"] {
      let terms = original_terms(fields.get(key));
      update_terms(&mut fields, key, terms);
    }
    assert_eq!(fields, original);
    let mut categories = original_terms(fields.get("category"));
    assert_eq!(term_label(&categories[0]).as_deref(), Some("编程 / Rust"));
    categories.pop();
    update_terms(&mut fields, "category", categories);
    assert_eq!(fields["category"][0], original["category"][0]);
    assert_eq!(fields["permalink"], original["permalink"]);
    assert_eq!(fields["custom"], original["custom"]);
    assert!(!fields.contains_key("categories"));
    let tags = original_terms(fields.get("tags"));
    assert_eq!(
      tags,
      [Value::String("GUI".into()), Value::String("Linux".into())]
    );
    update_terms(&mut fields, "tags", vec![]);
    assert!(!fields.contains_key("tags"));
  }

  #[test]
  fn draft_directory_defaults_can_be_overridden() {
    let path = Path::new("_drafts/a.md");
    assert!(flag(&Fields::new(), path, "draft"));
    let fields = Fields::from([("draft".into(), Value::Bool(false))]);
    assert!(!flag(&fields, path, "draft"));
    assert!(!flag(&Fields::new(), Path::new("_posts/a.md"), "draft"));
  }
}
