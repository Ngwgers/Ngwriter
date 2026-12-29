use crate::workspace::Catalog;
use adw::prelude::*;
use gtk::{Box as GtkBox, Button, Label, ListBox, Orientation, ScrolledWindow, SearchEntry};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagementAction {
  Open(PathBuf),
  Trash(PathBuf),
  Recover(PathBuf),
  Restore(String),
  Purge(String),
}

#[derive(Clone, Debug)]
pub struct ManagedDocument {
  pub path: PathBuf,
  pub title: String,
  pub collection: String,
  pub classification: String,
  pub state: String,
  pub categories: Vec<String>,
  pub tags: Vec<String>,
}

pub fn metadata_terms(markdown: &str) -> (Vec<String>, Vec<String>) {
  fn push(terms: &mut Vec<String>, text: &str) {
    if !text.trim().is_empty() && !terms.iter().any(|term| term == text) {
      terms.push(text.to_owned());
    }
  }
  fn collect(value: &serde_yaml::Value, terms: &mut Vec<String>, scalar: bool) {
    match value {
      serde_yaml::Value::Sequence(items) => {
        for item in items {
          collect(item, terms, false);
        }
      }
      serde_yaml::Value::String(text) if scalar => {
        for term in text.split([',', '，']) {
          push(terms, term.trim());
        }
      }
      serde_yaml::Value::String(text) => push(terms, text),
      serde_yaml::Value::Number(number) => push(terms, &number.to_string()),
      serde_yaml::Value::Bool(value) => push(terms, &value.to_string()),
      _ => {}
    }
  }
  let Ok((fields, _)) = crate::explo::parse_frontmatter(markdown) else {
    return Default::default();
  };
  let values = |keys: [&str; 2]| {
    let mut terms = Vec::new();
    for key in keys {
      if let Some(value) = fields.get(key) {
        collect(value, &mut terms, true);
      }
    }
    terms
  };
  (values(["categories", "category"]), values(["tags", "tag"]))
}

impl ManagedDocument {
  fn search_key(&self) -> String {
    format!(
      "{}\n{}\n{}\n{}",
      self.title,
      self.path.display(),
      self.categories.join("\n"),
      self.tags.join("\n")
    )
    .to_lowercase()
  }
}

#[derive(Clone, Copy)]
enum Field {
  Category,
  Tag,
  State,
}

impl Field {
  fn values(self, document: &ManagedDocument) -> &[String] {
    match self {
      Self::Category => &document.categories,
      Self::Tag => &document.tags,
      Self::State => std::slice::from_ref(&document.state),
    }
  }

  fn choices<'a>(self, documents: impl Iterator<Item = &'a ManagedDocument>) -> Vec<String> {
    let mut options = BTreeSet::new();
    for document in documents {
      let values = self.values(document);
      if values.is_empty() {
        // Metadata never contains an empty term. Keep this distinct from "all".
        options.insert(String::new());
      } else {
        options.extend(values.iter().cloned());
      }
    }
    options.into_iter().collect()
  }
}

struct FilterRow {
  field: Field,
  row: adw::ComboRow,
  choices: RefCell<Vec<String>>,
}

impl FilterRow {
  fn new(field: Field, title: &str) -> Self {
    let row = adw::ComboRow::builder()
      .use_markup(false)
      .expression(gtk::PropertyExpression::new(
        gtk::StringObject::static_type(),
        None::<gtk::Expression>,
        "string",
      ))
      .title(title)
      .use_subtitle(true)
      .subtitle_lines(1)
      .build();
    Self {
      field,
      row,
      choices: RefCell::new(Vec::new()),
    }
  }

  fn selection(&self) -> Option<(Field, String)> {
    let index = self.row.selected().checked_sub(1)?;
    let value = self.choices.borrow().get(index as usize)?.clone();
    Some((self.field, value))
  }

  fn populate(&self, choices: Vec<String>, keep_selection: bool) -> bool {
    let available = choices.len() > 1;
    let selected = self
      .selection()
      .filter(|_| keep_selection && available)
      .and_then(|(_, value)| choices.iter().position(|item| item == &value))
      .map_or(0, |index| index as u32 + 1);
    let missing = match self.field {
      Field::Category => "未分类",
      Field::Tag => "无标签",
      Field::State => "未知",
    };
    let labels = gtk::StringList::new(&["不限"]);
    for value in &choices {
      if value.is_empty() {
        labels.append(missing);
      } else if value == missing || value == "不限" {
        labels.append(&format!("“{value}”"));
      } else {
        labels.append(value);
      }
    }
    *self.choices.borrow_mut() = choices;
    self.row.set_visible(available);
    self.row.set_enable_search(labels.n_items() > 8);
    self.row.set_model(Some(&labels));
    self.row.set_selected(selected);
    available
  }
}

struct ResultRow {
  row: adw::ActionRow,
  document: ManagedDocument,
  key: String,
}

fn matches_filters(document: &ManagedDocument, filters: &[(Field, String)]) -> bool {
  filters.iter().all(|(field, value)| {
    let values = field.values(document);
    if value.is_empty() {
      values.is_empty()
    } else {
      values.contains(value)
    }
  })
}

type ActionHandler = Rc<dyn Fn(ManagementAction)>;

pub struct ManagementPanel {
  root: adw::ToastOverlay,
  stack: adw::ViewStack,
  lists: RefCell<BTreeMap<String, ListBox>>,
  recoveries: ListBox,
  trash: ListBox,
  handler: Rc<RefCell<Option<ActionHandler>>>,
  search: SearchEntry,
  filters: [FilterRow; 3],
  filter_button: gtk::MenuButton,
  clear_filters: Button,
  updating_filters: Cell<bool>,
  results: RefCell<Vec<ResultRow>>,
  progress: gtk::Spinner,
  error: gtk::Expander,
  detail: Label,
}

impl ManagementPanel {
  pub fn new() -> Rc<Self> {
    let root = adw::ToastOverlay::new();
    let layout = GtkBox::new(Orientation::Vertical, 12);
    root.set_child(Some(&layout));

    let stack = adw::ViewStack::new();
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    let switcher = adw::ViewSwitcher::new();
    switcher.set_stack(Some(&stack));
    switcher.set_policy(adw::ViewSwitcherPolicy::Narrow);
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&switcher));
    let search_bar = GtkBox::new(Orientation::Horizontal, 6);
    search_bar.set_margin_start(12);
    search_bar.set_margin_end(12);
    let search = SearchEntry::new();
    search.set_placeholder_text(Some("搜索标题、路径、分类和标签"));
    search.set_hexpand(true);
    search_bar.append(&search);
    let filters = [
      FilterRow::new(Field::Category, "分类"),
      FilterRow::new(Field::Tag, "标签"),
      FilterRow::new(Field::State, "状态"),
    ];
    let options = ListBox::new();
    options.add_css_class("boxed-list");
    options.set_selection_mode(gtk::SelectionMode::None);
    options.set_width_request(230);
    for filter in &filters {
      options.append(&filter.row);
    }
    let popover = gtk::Popover::new();
    popover.set_child(Some(&options));
    let filter_button = gtk::MenuButton::new();
    filter_button.set_label("筛选");
    filter_button.set_popover(Some(&popover));
    filter_button.set_visible(false);
    let clear_filters = Button::with_label("清除筛选");
    clear_filters.add_css_class("flat");
    clear_filters.set_visible(false);
    search_bar.append(&clear_filters);
    search_bar.append(&filter_button);
    let progress = gtk::Spinner::new();
    progress.set_visible(false);
    header.pack_start(&progress);
    let detail = Label::new(None);
    detail.set_wrap(true);
    detail.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    detail.set_selectable(true);
    detail.set_xalign(0.0);
    let error = gtk::Expander::new(None);
    error.set_child(Some(&detail));
    error.set_visible(false);
    error.set_margin_start(12);
    error.set_margin_end(12);

    let recoveries = ListBox::new();
    let trash = ListBox::new();
    for list in [&recoveries, &trash] {
      list.add_css_class("boxed-list");
      list.set_selection_mode(gtk::SelectionMode::None);
    }

    let lists = RefCell::new(BTreeMap::new());
    for name in ["updates", "posts", "other"] {
      let list = ListBox::new();
      list.add_css_class("boxed-list");
      list.set_selection_mode(gtk::SelectionMode::None);
      add_collection_page(&stack, name, &list);
      lists.borrow_mut().insert(name.to_owned(), list);
    }
    for (name, title, list) in [
      ("recoveries", "恢复记录", &recoveries),
      ("trash", "回收站", &trash),
    ] {
      let scroll = ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(list)
        .build();
      let page = stack.add_titled(&scroll, Some(name), title);
      page.set_icon_name(Some(match name {
        "recoveries" => "document-revert-symbolic",
        _ => "user-trash-symbolic",
      }));
    }

    stack.set_margin_start(12);
    stack.set_margin_end(12);
    stack.set_margin_bottom(12);
    layout.append(&header);
    layout.append(&search_bar);
    layout.append(&error);
    layout.append(&stack);
    let panel = Rc::new(Self {
      root,
      stack,
      lists,
      recoveries,
      trash,
      handler: Rc::new(RefCell::new(None)),
      search,
      filters,
      filter_button,
      clear_filters,
      updating_filters: Cell::new(false),
      results: RefCell::new(Vec::new()),
      progress,
      error,
      detail,
    });
    let panel_ref = Rc::downgrade(&panel);
    panel.search.connect_search_changed(move |_| {
      if let Some(panel) = panel_ref.upgrade() {
        panel.filter();
      }
    });
    let panel_ref = Rc::downgrade(&panel);
    panel.stack.connect_visible_child_name_notify(move |stack| {
      let content = !matches!(
        stack.visible_child_name().as_deref(),
        Some("recoveries" | "trash")
      );
      search_bar.set_visible(content);
      if content && let Some(panel) = panel_ref.upgrade() {
        panel.refresh_filters(false);
      }
    });
    for filter in &panel.filters {
      let panel_ref = Rc::downgrade(&panel);
      filter.row.connect_selected_notify(move |_| {
        if let Some(panel) = panel_ref.upgrade()
          && !panel.updating_filters.get()
        {
          panel.filter();
        }
      });
    }
    let panel_ref = Rc::downgrade(&panel);
    panel.clear_filters.connect_clicked(move |_| {
      if let Some(panel) = panel_ref.upgrade() {
        panel.reset_filters();
        panel.filter();
        panel.filter_button.grab_focus();
      }
    });
    let keys = gtk::EventControllerKey::new();
    let panel_ref = Rc::downgrade(&panel);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
      if key == gtk::gdk::Key::f
        && modifiers == gtk::gdk::ModifierType::CONTROL_MASK
        && let Some(panel) = panel_ref.upgrade()
        && panel.search.is_mapped()
      {
        panel.search.grab_focus();
        panel.search.select_region(0, -1);
        return gtk::glib::Propagation::Stop;
      }
      gtk::glib::Propagation::Proceed
    });
    panel.root.add_controller(keys);
    panel
  }

  pub fn widget(&self) -> &adw::ToastOverlay {
    &self.root
  }

  pub fn set_busy(&self, busy: bool) {
    self.stack.set_sensitive(!busy);
    self.filter_button.set_sensitive(!busy);
    self.clear_filters.set_sensitive(!busy);
    self.progress.set_visible(busy);
    self.progress.set_spinning(busy);
    if busy {
      self.error.set_visible(false);
    }
  }

  pub fn is_busy(&self) -> bool {
    self.progress.is_spinning()
  }

  pub fn show_error(&self, title: &str, detail: &str) {
    self.error.set_label(Some(title));
    self.error.set_expanded(false);
    self.detail.set_text(detail);
    self.error.set_visible(true);
  }

  pub fn notify(&self, message: &str) {
    let toast = adw::Toast::builder()
      .use_markup(false)
      .title(message)
      .build();
    self.root.add_toast(toast);
  }

  pub fn connect_action(&self, handler: impl Fn(ManagementAction) + 'static) {
    *self.handler.borrow_mut() = Some(Rc::new(handler));
  }

  fn selected_filters(&self) -> Vec<(Field, String)> {
    self
      .filters
      .iter()
      .filter_map(FilterRow::selection)
      .collect()
  }

  fn reset_filters(&self) {
    self.updating_filters.set(true);
    for filter in &self.filters {
      filter.row.set_selected(0);
    }
    self.updating_filters.set(false);
  }

  fn refresh_filters(&self, keep_selection: bool) {
    let Some(collection) = self.stack.visible_child_name() else {
      return;
    };
    let results = self.results.borrow();
    let documents = results
      .iter()
      .map(|item| &item.document)
      .filter(|document| normalized_collection(&document.collection) == collection.as_str());
    self.updating_filters.set(true);
    let mut available = false;
    for filter in &self.filters {
      let choices = filter.field.choices(documents.clone());
      available |= filter.populate(choices, keep_selection);
    }
    self.filter_button.set_visible(available);
    self.updating_filters.set(false);
    // After trashing a document the individual choices can still exist, while
    // their previous combination no longer matches any document.
    let filters = self.selected_filters();
    if !filters.is_empty() && !documents.clone().any(|doc| matches_filters(doc, &filters)) {
      self.reset_filters();
    }
    self.filter();
  }

  fn filter(&self) {
    let query = self.search.text().trim().to_lowercase();
    let filters = self.selected_filters();
    self.clear_filters.set_visible(!filters.is_empty());
    if filters.is_empty() {
      self.filter_button.set_label("筛选");
    } else {
      self
        .filter_button
        .set_label(&format!("筛选 ({})", filters.len()));
    }
    for item in self.results.borrow().iter() {
      item
        .row
        .set_visible(item.key.contains(&query) && matches_filters(&item.document, &filters));
    }
    for (name, list) in self.lists.borrow().iter() {
      let message = if query.is_empty() && filters.is_empty() {
        format!("没有{}", collection_title(name))
      } else {
        "没有匹配项".to_owned()
      };
      let empty = Label::new(Some(&message));
      empty.add_css_class("dim-label");
      empty.set_margin_top(24);
      empty.set_margin_bottom(24);
      list.set_placeholder(Some(&empty));
    }
  }

  pub fn set_documents(&self, documents: &[ManagedDocument], catalog: &Catalog, project: bool) {
    self.results.borrow_mut().clear();
    for list in self.lists.borrow().values() {
      clear_list(list);
    }
    clear_list(&self.recoveries);
    clear_list(&self.trash);

    for document in documents {
      let list = self.collection_list(normalized_collection(&document.collection));
      let row = crate::plain_action_row();
      row.set_title(&document.title);
      row.set_title_lines(2);
      row.set_tooltip_text(Some(&document.classification));
      let mut subtitle = document.path.display().to_string();
      if !document.categories.is_empty() {
        subtitle.push_str("\n分类：");
        subtitle.push_str(&document.categories.join("、"));
      }
      if !document.tags.is_empty() {
        subtitle.push_str("\n标签：");
        subtitle.push_str(&document.tags.join("、"));
      }
      row.set_subtitle(&subtitle);
      row.set_subtitle_lines(3);
      let state = Label::new(Some(&document.state));
      state.add_css_class("dim-label");
      row.add_suffix(&state);
      let open = Button::with_label("打开");
      self.bind(&open, ManagementAction::Open(document.path.clone()));
      row.add_suffix(&open);
      row.set_activatable_widget(Some(&open));
      let remove = Button::with_label("移入回收站");
      if project {
        remove.set_tooltip_text(Some("仅在本地回收，保留线上内容"));
      }
      remove.add_css_class("flat");
      self.bind(&remove, ManagementAction::Trash(document.path.clone()));
      row.add_suffix(&remove);
      list.append(&row);
      self.results.borrow_mut().push(ResultRow {
        row,
        document: document.clone(),
        key: document.search_key(),
      });
    }
    self.refresh_filters(true);

    for item in &catalog.recoveries {
      let row = crate::plain_action_row();
      row.set_title(&item.path.display().to_string());
      row.set_subtitle("检测到尚未保存的恢复版本");
      let recover = Button::with_label("恢复为新文档");
      self.bind(&recover, ManagementAction::Recover(item.path.clone()));
      row.add_suffix(&recover);
      self.recoveries.append(&row);
    }
    add_empty(&self.recoveries, "没有待恢复版本");

    for item in &catalog.trash {
      let row = crate::plain_action_row();
      let date = gtk::glib::DateTime::from_unix_local(item.deleted)
        .and_then(|date| date.format("%Y-%m-%d %H:%M:%S"))
        .map(|date| date.to_string())
        .unwrap_or_default();
      let mut subtitle = format!("{}\n{date}", item.path.display());
      if let Some(target) = &item.converted_to {
        subtitle.push_str(&format!("\n已转至 {}", target.display()));
      }
      row.set_title(&item.title);
      row.set_title_lines(2);
      row.set_subtitle(&subtitle);
      row.set_subtitle_selectable(true);
      let restore = Button::with_label("恢复");
      self.bind(&restore, ManagementAction::Restore(item.id.clone()));
      row.add_suffix(&restore);
      let purge = Button::with_label("永久删除");
      purge.add_css_class("flat");
      purge.set_valign(gtk::Align::Center);
      let handler = Rc::clone(&self.handler);
      let root = self.root.downgrade();
      let id = item.id.clone();
      let title = item.title.clone();
      purge.connect_clicked(move |_| {
        let Some(root) = root.upgrade() else { return };
        let dialog =
          adw::AlertDialog::new(Some("永久删除此副本？"), Some("本地回收副本将无法恢复"));
        let info = crate::plain_action_row();
        info.set_title(&title);
        info.set_subtitle(&subtitle);
        let group = adw::PreferencesGroup::new();
        group.add(&info);
        dialog.set_extra_child(Some(&group));
        dialog.add_response("cancel", "取消");
        dialog.add_response("purge", "永久删除");
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.set_response_appearance("purge", adw::ResponseAppearance::Destructive);
        let handler = Rc::clone(&handler);
        let id = id.clone();
        dialog.connect_response(Some("purge"), move |_, _| {
          if let Some(handler) = handler.borrow().as_ref() {
            handler(ManagementAction::Purge(id.clone()));
          }
        });
        dialog.present(Some(&root));
      });
      row.add_suffix(&purge);
      self.trash.append(&row);
    }
    add_empty(&self.trash, "回收站为空");
  }

  fn collection_list(&self, collection: &str) -> ListBox {
    if let Some(list) = self.lists.borrow().get(collection) {
      return list.clone();
    }
    let list = ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);
    add_collection_page(&self.stack, collection, &list);
    self
      .lists
      .borrow_mut()
      .insert(collection.to_owned(), list.clone());
    list
  }

  fn bind(&self, button: &Button, action: ManagementAction) {
    button.set_valign(gtk::Align::Center);
    let handler = Rc::clone(&self.handler);
    button.connect_clicked(move |_| {
      if let Some(handler) = handler.borrow().as_ref() {
        handler(action.clone());
      }
    });
  }
}

fn clear_list(list: &ListBox) {
  while let Some(child) = list.row_at_index(0) {
    list.remove(&child);
  }
}

fn add_collection_page(stack: &adw::ViewStack, name: &str, list: &ListBox) {
  let scroll = ScrolledWindow::builder()
    .hexpand(true)
    .vexpand(true)
    .child(list)
    .build();
  let page = stack.add_titled(&scroll, Some(name), collection_title(name));
  page.set_icon_name(Some(match name {
    "updates" => "document-edit-symbolic",
    "posts" => "document-open-symbolic",
    "other" => "text-x-generic-symbolic",
    _ => "text-x-generic-symbolic",
  }));
}

fn collection_title(name: &str) -> &str {
  match name {
    "updates" | "update" => "动态",
    "posts" | "post" | "articles" | "article" => "文章",
    "other" => "其他",
    value => value,
  }
}

fn normalized_collection(name: &str) -> &str {
  match name {
    "doc" | "docs" => "other",
    "post" | "articles" | "article" => "posts",
    "update" => "updates",
    _ => name,
  }
}

fn add_empty(list: &ListBox, text: &str) {
  if list.first_child().is_none() {
    let label = Label::new(Some(text));
    label.set_margin_top(24);
    label.set_margin_bottom(24);
    label.add_css_class("dim-label");
    list.append(&label);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn search_uses_metadata_values_and_not_collection_or_classification() {
    let (categories, tags) = metadata_terms(
      "---\r\ncategories: [[技术, 数学], 演示]\r\ncategory: 日志\r\ntags: [TeX, 数学]\r\n...\r\n正文",
    );
    assert_eq!(categories, ["技术", "数学", "演示", "日志"]);
    assert_eq!(tags, ["TeX", "数学"]);
    let document = ManagedDocument {
      path: "_posts/Math.md".into(),
      title: "A & B <C>".into(),
      collection: "posts".into(),
      classification: "动态时间线".into(),
      state: "可见".into(),
      categories,
      tags,
    };
    let key = document.search_key();
    for term in [
      "技术",
      "数学",
      "演示",
      "日志",
      "tex",
      "a & b <c>",
      "math.md",
    ] {
      assert!(key.contains(term), "{term}");
    }
    for term in ["动态", "可见", "categories", "正文"] {
      assert!(!key.contains(term), "{term}");
    }
    let (categories, tags) =
      metadata_terms("---\ncategories: 观测日志, 技术，数学, 技术\ntag: ['A,B', 'C，D']\n---\n");
    assert_eq!(categories, ["观测日志", "技术", "数学"]);
    assert_eq!(tags, ["A,B", "C，D"]);
    assert_eq!(metadata_terms("categories: 忽略正文"), Default::default());
    assert_eq!(
      metadata_terms("---\ntags: [broken\n---\n"),
      Default::default()
    );
  }

  #[test]
  fn exact_filters_are_independent_and_combined() {
    let document = ManagedDocument {
      path: "_posts/post.md".into(),
      title: "数学".into(),
      collection: "posts".into(),
      classification: String::new(),
      state: "草稿".into(),
      categories: vec!["演示".into()],
      tags: vec!["数学".into(), "TeX".into()],
    };
    let mut other = document.clone();
    other.categories.clear();
    other.state = "可见".into();
    let documents = [&document, &other];
    assert_eq!(Field::Category.choices(documents.into_iter()), ["", "演示"]);
    assert_eq!(Field::Tag.choices(documents.into_iter()), ["TeX", "数学"]);
    let filters = [
      (Field::Category, "演示".into()),
      (Field::Tag, "数学".into()),
      (Field::State, "草稿".into()),
    ];
    assert!(matches_filters(&document, &filters));
    assert!(!matches_filters(&other, &filters));
    assert!(matches_filters(&other, &[(Field::Category, String::new())]));
    assert!(!matches_filters(
      &document,
      &[(Field::Category, "数学".into())]
    ));
    assert!(!matches_filters(&document, &[(Field::Tag, "数".into())]));
    assert!(!matches_filters(
      &document,
      &[(Field::State, "可见".into())]
    ));
    assert!(matches_filters(&document, &[]));
  }
}
