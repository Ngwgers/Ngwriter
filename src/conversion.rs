use super::*;
use project_config::{CreateDocument, ProjectConfig};
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::path::Path;
use storage::{Document, StorageError};

pub fn directory_collection<'a>(config: &'a ProjectConfig, path: &Path) -> Option<&'a str> {
  let mut matches = config.collections.iter().filter(|(name, rule)| {
    path.parent() == Some(Path::new(&rule.create.directory))
      || rule
        .identify
        .source_prefix
        .as_ref()
        .is_some_and(|prefix| path.starts_with(prefix))
      || (name.as_str() == "posts" && path.starts_with("_drafts"))
  });
  let (name, _) = matches.next()?;
  matches.next().is_none().then_some(name)
}

pub fn connect(writer: &ManagedWriter, menu: &gtk::Box, popover: &gtk::Popover) {
  let Some(config) = writer.state.project_config.as_ref() else {
    return;
  };
  let mut names = config.collections.keys().cloned().collect::<Vec<_>>();
  if !config.collections.contains_key("other") {
    names.push("other".into());
  }
  for name in names {
    let action = Button::with_label(collection_label(&name));
    action.add_css_class("flat");
    let state = Rc::clone(&writer.state);
    let target = name.clone();
    let weak = action.downgrade();
    popover.connect_show(move |_| {
      if let Some(button) = weak.upgrade() {
        let current = state
          .project_config
          .as_ref()
          .and_then(|config| directory_collection(config, &state.path.borrow()));
        let plain_page = current.is_none()
          && !state.path.borrow().starts_with("_drafts")
          && state.path.borrow().parent() == Some(Path::new(""));
        button.set_visible(current != Some(target.as_str()) && !(plain_page && target == "other"));
      }
    });
    let writer = writer.clone();
    let popup = popover.downgrade();
    action.connect_clicked(move |_| {
      if let Some(popover) = popup.upgrade() {
        popover.popdown();
      }
      start(&writer, &name, false);
    });
    menu.append(&action);
  }
}

pub fn start(writer: &ManagedWriter, target: &str, from_capture: bool) {
  let state = &writer.state;
  if state.converting.get()
    || !writer.window.is_sensitive()
    || writer.window.visible_dialog().is_some()
  {
    return;
  }
  if !from_capture && !writer_has_document(state) {
    writer.status.set_text("请先创建文档");
    return;
  }
  let same = writer.capture.path().as_ref() == Some(&*state.path.borrow());
  if !from_capture && same && writer.capture.in_use() {
    writer.status.set_text("请先关闭这篇速记");
    return;
  }
  if from_capture && !writer.capture.begin_conversion() {
    return;
  }
  if !from_capture && same {
    writer.capture.set_locked(true);
  }
  state.converting.set(true);
  cancel_writer_timer(state);
  writer.window.set_sensitive(false);
  let target = target.to_owned();
  let writer = writer.clone();
  glib::MainContext::default().spawn_local(async move {
    let result = convert(&writer, &target, from_capture).await;
    writer.window.set_sensitive(true);
    writer.state.converting.set(false);
    if from_capture || same {
      writer.capture.set_locked(false);
    }
    match result {
      Ok(Some((doc, moved))) => {
        writer.select(Some(doc));
        writer.buffer.place_cursor(&writer.buffer.end_iter());
        if from_capture {
          writer.capture.window.set_visible(false);
        }
        if moved {
          writer
            .status
            .set_text(&format!("已转换为{}", collection_label(&target)));
          refresh_open_manager(&writer.state);
        } else {
          writer.status.set_text("已打开");
        }
        writer.window.present();
        if let Some(editor) = writer.state.editor.borrow().as_ref() {
          editor.grab_focus();
        }
      }
      Ok(None) => {}
      Err(detail) if from_capture => writer.capture.error("转换失败", &detail),
      Err(detail) => {
        writer.status.set_text("转换失败");
        let alert = adw::AlertDialog::new(Some("无法转换文档"), Some(&detail));
        alert.set_body_use_markup(false);
        alert.add_response("ok", "关闭");
        alert.present(Some(&writer.window));
      }
    }
  });
}

async fn convert(
  writer: &ManagedWriter,
  target: &str,
  from_capture: bool,
) -> Result<Option<(Document, bool)>, String> {
  let state = &writer.state;
  let config = state.project_config.as_ref().ok_or("需要项目配置")?;
  let capture = if from_capture {
    Some(writer.capture.conversion_source().await?)
  } else {
    None
  };
  writer
    .save_before_switch()
    .await
    .map_err(|(_, detail)| detail)?;
  let source = if let Some(doc) = capture {
    doc
  } else {
    Document {
      path: state.path.borrow().clone(),
      text: state.baseline.borrow().clone().ok_or("请先保存文档")?,
    }
  };
  if from_capture && config.capture.default_collection == target {
    return Ok(Some((source, false)));
  }
  let (fields, body) = match split_capture_frontmatter(&source.text) {
    Some(parts) => parts,
    None if source.text.starts_with("---\n") || source.text.starts_with("---\r\n") => {
      return Err("请检查文档开头的 YAML".into());
    }
    None => (BTreeMap::new(), source.text.as_str()),
  };
  let parent = if from_capture {
    &writer.capture.window
  } else {
    &writer.window
  };
  if !from_capture {
    writer.window.set_sensitive(true);
  }
  let Some(created) = confirm(parent, config, &source.path, target, fields, body).await? else {
    return Ok(None);
  };
  writer.window.set_sensitive(false);
  let body = body.to_owned();
  let project = config.project_root.clone();
  let target = target.to_owned();
  let old_path = source.path.clone();
  let status = if from_capture {
    &writer.capture.feedback.status
  } else {
    &writer.status
  };
  status.set_text("转换中");
  state.overlay.begin();
  let result = run_workspace(state, move |session| {
    let items = session.conversion_attachments(&source.path, &source.text)?;
    let (text, attachments) = relocate(&source.path, &created, body, items)?;
    verify_collection(session, &source.path, &created.path, &text, &target)?;
    let request =
      workspace::SaveRequest::new(Some(project), created.path, None, text.clone(), attachments);
    let path = session.convert_request(source, request)?;
    Ok(Document { path, text })
  })
  .await;
  match result {
    Ok(doc) => {
      state.overlay.finish("已转换", true, None);
      writer.capture.forget(&old_path);
      Ok(Some((doc, true)))
    }
    Err(error) => {
      state.overlay.finish("转换失败", false, Some(&error));
      Err(error)
    }
  }
}

// Check the proposed document against the same timeline roots and source
// prefixes as the manager before making any changes to either path.
fn verify_collection(
  session: &workspace::Session,
  source: &Path,
  path: &Path,
  text: &str,
  target: &str,
) -> storage::Result<()> {
  let config = session
    .project_config()
    .ok_or_else(|| StorageError::InvalidPath("需要项目配置".into()))?;
  let mut sources = session
    .catalog()?
    .notes
    .into_iter()
    .filter(|entry| entry.path != source && entry.path != path)
    .filter_map(|entry| session.read(&entry.path).ok())
    .map(|doc| (doc.path, doc.text))
    .collect::<BTreeMap<_, _>>();
  sources.insert(path.into(), text.into());
  let result = explo::classify_catalog(config, &sources)
    .and_then(|mut results| {
      results
        .remove(path)
        .ok_or_else(|| explo::ClassificationError::InvalidPath("无法识别新路径".into()))?
    })
    .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
  let actual = result
    .collection
    .as_deref()
    .or_else(|| directory_collection(config, path))
    .unwrap_or("other");
  if result.kind == explo::ContentKind::Ambiguous
    || (actual != target && !(actual == "other" && matches!(target, "doc" | "docs")))
  {
    return Err(StorageError::InvalidPath("目标路径与栏目规则不符".into()));
  }
  Ok(())
}

fn prepare(
  config: &ProjectConfig,
  source: &Path,
  target: &str,
  mut fields: BTreeMap<String, Value>,
  body: &str,
) -> Result<CreateDocument, String> {
  if fields
    .get("title")
    .and_then(Value::as_str)
    .is_none_or(|s| s.trim().is_empty())
  {
    let title = draft_title(body).unwrap_or_else(|| {
      source
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
    });
    fields.insert("title".into(), Value::String(title));
  }
  if (source.starts_with("_drafts") && !fields.contains_key("draft"))
    || config
      .collections
      .get(target)
      .and_then(|rule| rule.create.defaults.get("draft"))
      .and_then(Value::as_bool)
      == Some(true)
  {
    fields.insert("draft".into(), Value::Bool(true));
  }
  if let Some(layout) = fields.get("layout").and_then(Value::as_str)
    && (matches!(layout, "doc" | "doc-category" | "post" | "page")
      || config
        .collections
        .values()
        .any(|rule| rule.identify.timeline_layout.as_deref() == Some(layout)))
  {
    fields.remove("layout");
  }
  fields.remove("permalink");
  if target == "other" && !config.collections.contains_key(target) {
    let path = PathBuf::from(source.file_name().ok_or("缺少文件名")?);
    return Ok(CreateDocument {
      attachments_directory: config
        .page_attachments(&path, &fields)
        .ok_or("请检查附件目录配置")?,
      path,
      frontmatter: fields,
      missing_required_fields: Vec::new(),
    });
  }
  let doc = config
    .create_document(target, &fields)
    .map_err(|e| e.to_string())?;
  if !doc.missing_required_fields.is_empty() {
    let missing = doc
      .missing_required_fields
      .iter()
      .map(|field| metadata_field_label(field, false))
      .collect::<Vec<_>>();
    return Err(format!("请填写{}", missing.join("、")));
  }
  if doc.path == source {
    return Err("目标路径与原文档相同".into());
  }
  Ok(doc)
}

fn page_path(
  config: &ProjectConfig,
  name: &str,
  fields: &BTreeMap<String, Value>,
  source: &Path,
) -> Result<(PathBuf, PathBuf), &'static str> {
  if !name.ends_with(".md")
    || name.contains(['\\', ':'])
    || name.chars().any(char::is_control)
    || name
      .split('/')
      .any(|part| part.is_empty() || part.starts_with('.') || part.trim() != part)
  {
    return Err("请输入相对路径，扩展名为 .md");
  }
  let path = PathBuf::from(name);
  if path == source {
    return Err("目标路径与原文档相同");
  }
  let directory = config
    .page_attachments(&path, fields)
    .ok_or("请换用其他目录")?;
  Ok((path, directory))
}

fn info(group: &adw::PreferencesGroup, label: &str, value: &str) -> adw::ActionRow {
  let row = plain_action_row();
  row.set_title(label);
  row.set_subtitle(value);
  row.set_subtitle_selectable(true);
  group.add(&row);
  row
}

async fn confirm(
  parent: &adw::ApplicationWindow,
  config: &ProjectConfig,
  source: &Path,
  target: &str,
  fields: BTreeMap<String, Value>,
  body: &str,
) -> Result<Option<CreateDocument>, String> {
  let mut doc = prepare(config, source, target, fields.clone(), body)?;
  let dialog = adw::AlertDialog::new(
    Some(&format!("转换为{}？", collection_label(target))),
    Some("原文档移入回收站，推送后移除旧路径"),
  );
  dialog.add_response("cancel", "取消");
  dialog.add_response("move", "转换");
  dialog.set_response_appearance("move", adw::ResponseAppearance::Suggested);
  dialog.set_default_response(Some("cancel"));
  dialog.set_close_response("cancel");
  let group = adw::PreferencesGroup::new();
  info(
    &group,
    "原位置",
    &project_relative_source_path(config, source),
  );
  let custom = target == "other" && !config.collections.contains_key(target);
  let entry = adw::EntryRow::builder().use_markup(false).build();
  if custom {
    entry.set_title(&format!(
      "保存到 {} 下",
      project_relative_source_path(config, Path::new(""))
    ));
    entry.set_text(&doc.path.to_string_lossy());
    group.add(&entry);
  } else {
    info(
      &group,
      "新位置",
      &project_relative_source_path(config, &doc.path),
    );
  }
  let assets = info(
    &group,
    "附件目录",
    &project_relative_source_path(config, &doc.attachments_directory),
  );
  if custom {
    let config = config.clone();
    let source = source.to_owned();
    let values = doc.frontmatter.clone();
    let weak = dialog.downgrade();
    let validate = move |entry: &adw::EntryRow| {
      let Some(dialog) = weak.upgrade() else { return };
      let result = page_path(&config, &entry.text(), &values, &source);
      dialog.set_response_enabled("move", result.is_ok());
      match result {
        Ok((_, dir)) => assets.set_subtitle(&project_relative_source_path(&config, &dir)),
        Err(message) => assets.set_subtitle(message),
      }
    };
    validate(&entry);
    entry.connect_changed(validate);
  }
  if doc.frontmatter.get("draft").and_then(Value::as_bool) == Some(true) {
    info(&group, "发布状态", "草稿");
  }
  if fields.get("layout") != doc.frontmatter.get("layout") {
    info(
      &group,
      "页面布局",
      doc
        .frontmatter
        .get("layout")
        .and_then(Value::as_str)
        .unwrap_or("自动"),
    );
  }
  let keep_link = adw::SwitchRow::builder()
    .use_markup(false)
    .title("保留固定链接")
    .build();
  if let Some(link) = fields.get("permalink").and_then(Value::as_str) {
    if let Some(default) = doc.frontmatter.get("permalink").and_then(Value::as_str) {
      info(&group, "固定链接", default);
    } else {
      keep_link.set_subtitle(link);
      group.add(&keep_link);
    }
  }
  dialog.set_extra_child(Some(&group));
  if dialog.choose_future(Some(parent)).await != "move" {
    return Ok(None);
  }
  if keep_link.is_active()
    && let Some(value) = fields.get("permalink")
  {
    doc.frontmatter.insert("permalink".into(), value.clone());
  }
  if custom {
    (doc.path, doc.attachments_directory) =
      page_path(config, &entry.text(), &doc.frontmatter, source)?;
  }
  Ok(Some(doc))
}

fn relocate(
  source: &Path,
  target: &CreateDocument,
  body: String,
  mut items: Vec<workspace::Attachment>,
) -> storage::Result<(String, Vec<workspace::Attachment>)> {
  let yaml = serde_yaml::to_string(&target.frontmatter)
    .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
  let mut text = format!("---\n{yaml}---\n\n{body}");
  relocate_assets(
    source,
    &target.path,
    &target.attachments_directory,
    &mut text,
    &mut items,
  )?;
  Ok((text, items))
}

// Mark possible destinations, then let the same Markdown parser used by the
// preview distinguish real links from code samples and unused definitions.
fn link_targets(markdown: &str) -> storage::Result<Vec<String>> {
  let html =
    preview::render_markdown(markdown).map_err(|e| StorageError::InvalidPath(e.to_string()))?;
  Ok(
    html
      .split('<')
      .filter_map(|tag| {
        let link = tag
          .strip_prefix("a href=\"")
          .or_else(|| tag.strip_prefix("img src=\""))?;
        Some(link.split_once('"')?.0.replace("&amp;", "&"))
      })
      .collect(),
  )
}

fn decoded_link(link: &str) -> Option<PathBuf> {
  let bytes = glib::Uri::unescape_bytes(link, Some("/\\")).ok()?;
  let path = std::str::from_utf8(&bytes).ok()?;
  Some(PathBuf::from(path.strip_prefix("./").unwrap_or(path)))
}

pub(crate) fn relocate_assets(
  source: &Path,
  target: &Path,
  directory: &Path,
  text: &mut String,
  assets: &mut [workspace::Attachment],
) -> storage::Result<()> {
  if assets.is_empty() {
    return Ok(());
  }
  let mut links = BTreeMap::new();
  for item in assets {
    let name = item
      .path
      .file_name()
      .ok_or_else(|| StorageError::InvalidPath("附件缺少文件名".into()))?;
    let dest = directory.join(name);
    let old = relative_path(source.parent().unwrap_or(Path::new("")), &item.path);
    links.insert(old, materials::link(target, &dest));
    item.path = dest;
  }
  let (mut fields, body) = split_capture_frontmatter(text)
    .map_or((None, text.as_str()), |(fields, body)| (Some(fields), body));
  let mut header = text[..text.len() - body.len()].to_owned();
  if let Some(fields) = fields.as_mut()
    && let Some(cover) = fields
      .get("cover")
      .and_then(Value::as_str)
      .and_then(decoded_link)
    && let Some(new) = links.get(&cover)
  {
    fields.insert("cover".into(), Value::String(new.clone()));
    let yaml =
      serde_yaml::to_string(&fields).map_err(|e| StorageError::InvalidPath(e.to_string()))?;
    header = format!("---\n{yaml}---\n\n");
  }
  let mut prefix = "ngwriter-ref-".to_owned();
  while body.contains(&prefix) {
    prefix.push('x');
  }
  let mut marked = String::new();
  let mut positions = Vec::new();
  let mut last = 0;
  for (index, _) in body.match_indices(']') {
    if index < last {
      continue;
    }
    let after = &body[index + 1..];
    let Some(tail) = after.strip_prefix('(').or_else(|| after.strip_prefix(':')) else {
      continue;
    };
    let tail = tail.trim_start();
    let (url, length) = if let Some(inside) = tail.strip_prefix('<') {
      let Some((url, _)) = inside.split_once('>') else {
        continue;
      };
      (url, url.len() + 2)
    } else {
      let length = tail
        .find(|c: char| c == ')' || c.is_whitespace())
        .unwrap_or(tail.len());
      (&tail[..length], length)
    };
    let Some(new) = decoded_link(url).and_then(|old| links.get(&old)) else {
      continue;
    };
    let start = body.len() - tail.len();
    marked.push_str(&body[last..start]);
    marked.push_str(&format!("{prefix}{}", positions.len()));
    last = start + length;
    positions.push((start, last, new));
  }
  marked.push_str(&body[last..]);
  let original = link_targets(body)?;
  let identified = link_targets(&marked)?;
  let mut converted = body.to_owned();
  let mut used = std::collections::BTreeSet::new();
  for link in identified {
    if let Some(index) = link
      .strip_prefix(&prefix)
      .and_then(|s| s.parse::<usize>().ok())
    {
      used.insert(index);
    }
  }
  for (index, (start, end, new)) in positions.into_iter().enumerate().rev() {
    if used.contains(&index) {
      converted.replace_range(start..end, new);
    }
  }
  let expected = original.iter().map(|url| {
    decoded_link(url)
      .and_then(|old| links.get(&old))
      .unwrap_or(url)
  });
  if !expected.eq(link_targets(&converted)?.iter()) {
    return Err(StorageError::InvalidPath("无法安全更新附件链接".into()));
  }
  header.push_str(&converted);
  *text = header;
  Ok(())
}
