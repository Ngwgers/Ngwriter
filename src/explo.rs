//! Ngwg source and Explo collection classification.

use crate::project_config::ProjectConfig;
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentKind {
  Update,
  Post,
  Timeline,
  Doc,
  Page,
  Ambiguous,
  Unknown,
}

#[derive(Clone, Debug)]
pub struct Classification {
  pub kind: ContentKind,
  /// Configured collection key, absent when the classification is unresolved.
  pub collection: Option<String>,
  pub reasons: Vec<String>,
  pub warnings: Vec<String>,
  /// Eligible for the current public site data, including the not-hidden rule.
  pub visible: bool,
  pub hidden: bool,
  pub draft: bool,
  pub publish_at: Option<String>,
  pub pinned: bool,
  /// Effective URL after Ngwg's path and permalink rules.
  pub url: Option<String>,
}

#[derive(Debug)]
pub enum ClassificationError {
  Io(std::io::Error),
  Yaml(serde_yaml::Error),
  InvalidPath(String),
  Configuration(String),
}

impl fmt::Display for ClassificationError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Io(error) => write!(f, "{error}"),
      Self::Yaml(error) => write!(f, "{error}"),
      Self::InvalidPath(error) => write!(f, "{error}"),
      Self::Configuration(error) => write!(f, "{error}"),
    }
  }
}

impl Error for ClassificationError {}

impl From<std::io::Error> for ClassificationError {
  fn from(error: std::io::Error) -> Self {
    Self::Io(error)
  }
}

impl From<serde_yaml::Error> for ClassificationError {
  fn from(error: serde_yaml::Error) -> Self {
    Self::Yaml(error)
  }
}

#[derive(Clone)]
struct SourcePage {
  path: PathBuf,
  kind: SourceKind,
  layout: Option<String>,
  url: String,
  hidden: bool,
  draft: bool,
  eligible: bool,
  publish_at: Option<String>,
  pinned: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
  Post,
  Page,
}

/// Classify one Markdown file using Ngwg path/URL rules and the Explo update
/// collection. `project_root` contains ngwg.yaml and `source_root` is its
/// resolved source_dir.
pub fn classify(
  project_root: &Path,
  source_root: &Path,
  path: &Path,
  markdown: &str,
) -> Result<Classification, ClassificationError> {
  classify_with_rules(
    project_root,
    source_root,
    path,
    markdown,
    "updates",
    "_posts",
    Some("updates"),
    Some("posts"),
  )
}

type CatalogClassifications = BTreeMap<PathBuf, Result<Classification, ClassificationError>>;

/// Build timeline roots once from the same local revisions shown in the list.
/// A malformed document should only affect its own classification.
pub fn classify_catalog(
  config: &ProjectConfig,
  sources: &BTreeMap<PathBuf, String>,
) -> Result<CatalogClassifications, ClassificationError> {
  let mut timeline_rules = config
    .collections
    .iter()
    .filter_map(|(name, collection)| {
      collection
        .identify
        .timeline_layout
        .as_deref()
        .map(|layout| (name.as_str(), layout))
    })
    .collect::<Vec<_>>();
  if timeline_rules.is_empty() && config.collections.contains_key("updates") {
    timeline_rules.push(("updates", "updates"));
  }
  let mut source_rules = config
    .collections
    .iter()
    .filter_map(|(name, collection)| {
      collection
        .identify
        .source_prefix
        .as_deref()
        .map(|prefix| (name.as_str(), prefix))
    })
    .collect::<Vec<_>>();
  if source_rules.is_empty() && config.collections.contains_key("posts") {
    source_rules.push(("posts", "_posts"));
  }
  let ngwg = read_yaml(&config.project_root.join("ngwg.yaml"))?;
  let docs_path = effective_docs_path(&config.project_root, &ngwg)?;
  let prefixes = source_rules
    .iter()
    .map(|(_, prefix)| *prefix)
    .collect::<Vec<_>>();
  let mut results = BTreeMap::new();
  let mut pages = Vec::with_capacity(sources.len());
  for (path, source) in sources {
    match validate_source_relative(path)
      .and_then(|()| parse_source_with_prefixes(path, source, &prefixes))
    {
      Ok(page) => pages.push(page),
      Err(error) => {
        results.insert(path.clone(), Err(error));
      }
    }
  }
  let timeline_roots = timeline_rules
    .iter()
    .map(|(_, layout)| {
      pages
        .iter()
        .filter(|candidate| {
          candidate.kind == SourceKind::Page
            && candidate.layout.as_deref() == Some(*layout)
            && candidate.eligible
            && !candidate.hidden
        })
        .collect::<Vec<_>>()
    })
    .collect::<Vec<_>>();
  for page in &pages {
    results.insert(
      page.path.clone(),
      Ok(classify_configured_page(
        page,
        &docs_path,
        &timeline_rules,
        &source_rules,
        &timeline_roots,
      )),
    );
  }
  Ok(results)
}

fn classify_configured_page(
  page: &SourcePage,
  docs_path: &str,
  timeline_rules: &[(&str, &str)],
  source_rules: &[(&str, &str)],
  timeline_roots: &[Vec<&SourcePage>],
) -> Classification {
  let path = &page.path;
  let is_doc = page.layout.as_deref() == Some("doc")
    || page.layout.as_deref() == Some("doc-category")
    || page.url.starts_with(docs_path);
  let source_matches = source_rules
    .iter()
    .filter(|(name, prefix)| {
      path_under_prefix(path, prefix) || (*name == "posts" && path_under_prefix(path, "_drafts"))
    })
    .collect::<Vec<_>>();
  let mut root_matches = Vec::new();
  let mut descendant_matches = Vec::new();
  for (index, roots) in timeline_roots.iter().enumerate() {
    if roots.iter().any(|root| root.path == page.path) {
      root_matches.push((index, roots));
    }
    if roots.len() == 1 && roots[0].path != page.path && page.url.starts_with(&roots[0].url) {
      descendant_matches.push((index, roots));
    }
  }

  let mut reasons = Vec::new();
  let mut warnings = Vec::new();
  let (kind, collection) = if is_doc {
    reasons.push(format!(
      "effective URL is under the Explo docs path '{docs_path}'"
    ));
    (ContentKind::Doc, Some("other".to_owned()))
  } else if source_matches.len() > 1 {
    reasons.push("source path matches more than one configured collection".into());
    warnings.push("choose one source prefix before assigning this document".into());
    (ContentKind::Ambiguous, None)
  } else if let Some((name, prefix)) = source_matches.first() {
    reasons.push(format!("source path is under configured prefix '{prefix}'"));
    (ContentKind::Post, Some((*name).to_owned()))
  } else if root_matches.iter().any(|(_, roots)| roots.len() > 1) {
    reasons.push("more than one visible timeline page uses this layout".into());
    warnings.push("resolve the duplicate timeline pages before assigning this document".into());
    (ContentKind::Ambiguous, None)
  } else if let Some((index, _)) = root_matches.first() {
    reasons.push("front matter uses a configured timeline layout".into());
    (
      ContentKind::Timeline,
      Some(timeline_rules[*index].0.to_owned()),
    )
  } else if descendant_matches.len() > 1
    || descendant_matches
      .iter()
      .any(|(index, _)| timeline_roots[*index].len() > 1)
  {
    reasons.push("effective URL matches more than one configured timeline".into());
    warnings.push("choose one timeline before assigning this document".into());
    (ContentKind::Ambiguous, None)
  } else if let Some((index, _)) = descendant_matches.first() {
    reasons.push("effective URL matches a configured timeline prefix".into());
    (
      ContentKind::Update,
      Some(timeline_rules[*index].0.to_owned()),
    )
  } else {
    reasons.push("no configured collection matches this document".into());
    (ContentKind::Page, None)
  };

  if page.hidden {
    reasons.push(
      "front matter hidden is truthy; Explo excludes this item from visible collections".into(),
    );
  }
  if page.draft {
    reasons.push(
      "front matter draft is true; Ngwg Core excludes this item from normal site data".into(),
    );
  }
  if let Some(publish_at) = &page.publish_at {
    if !page.eligible {
      reasons.push(format!(
        "publish_at '{publish_at}' is invalid or in the future"
      ));
    }
  }
  if page.hidden || page.draft || !page.eligible {
    warnings.push("the item is not currently eligible for public Explo collections".into());
  }
  Classification {
    kind,
    collection,
    reasons,
    warnings,
    visible: page.eligible && !page.hidden,
    hidden: page.hidden,
    draft: page.draft,
    publish_at: page.publish_at.clone(),
    pinned: page.pinned,
    url: Some(page.url.clone()),
  }
}

fn classify_with_rules(
  project_root: &Path,
  source_root: &Path,
  path: &Path,
  markdown: &str,
  timeline_layout: &str,
  post_prefix: &str,
  timeline_collection: Option<&str>,
  post_collection: Option<&str>,
) -> Result<Classification, ClassificationError> {
  validate_source_relative(path)?;
  let ngwg = read_yaml(&project_root.join("ngwg.yaml"))?;
  let docs_path = effective_docs_path(project_root, &ngwg)?;
  let mut sources = Vec::new();
  collect_markdown(source_root, source_root, &mut sources)?;
  let mut pages = Vec::with_capacity(sources.len());
  for source_path in sources {
    let source = if source_path == path {
      markdown.to_string()
    } else {
      fs::read_to_string(source_root.join(&source_path))?
    };
    pages.push(parse_source(&source_path, &source, post_prefix)?);
  }
  if !pages.iter().any(|page| page.path == path) {
    pages.push(parse_source(path, markdown, post_prefix)?);
  }

  let page = pages.iter().find(|page| page.path == path).ok_or_else(|| {
    ClassificationError::InvalidPath(format!("{} was not found in source_dir", path.display()))
  })?;
  let timelines = pages
    .iter()
    .filter(|candidate| {
      candidate.kind == SourceKind::Page
        && candidate.layout.as_deref() == Some(timeline_layout)
        && candidate.eligible
        && !candidate.hidden
    })
    .collect::<Vec<_>>();
  let is_timeline = page.kind == SourceKind::Page
    && page.layout.as_deref() == Some(timeline_layout)
    && page.eligible
    && !page.hidden;
  let is_doc = page.layout.as_deref() == Some("doc")
    || page.layout.as_deref() == Some("doc-category")
    || page.url.starts_with(&docs_path);
  let matching_timelines = timelines
    .iter()
    .filter(|timeline| timeline.path != page.path && page.url.starts_with(&timeline.url))
    .collect::<Vec<_>>();

  let mut reasons = Vec::new();
  let mut warnings = Vec::new();
  let kind = if is_timeline && timelines.len() > 1 {
    reasons.push("more than one visible layout: updates page is configured".into());
    warnings
      .push("resolve the duplicate Explo timeline pages before assigning this document".into());
    ContentKind::Ambiguous
  } else if is_timeline {
    reasons.push("front matter layout is 'updates'; this is the Explo timeline page".into());
    ContentKind::Timeline
  } else if is_doc {
    if page.layout.as_deref() == Some("doc") || page.layout.as_deref() == Some("doc-category") {
      reasons.push(format!(
        "layout '{}' is an Explo documentation layout",
        page.layout.as_deref().unwrap()
      ));
    } else {
      reasons.push(format!(
        "effective URL is under the Explo docs path '{docs_path}'"
      ));
    }
    if !matching_timelines.is_empty() {
      warnings.push("URL also matches the updates timeline prefix, but Explo excludes documentation from updates".into());
    }
    ContentKind::Doc
  } else if page.kind == SourceKind::Post {
    reasons.push("source path is under Ngwg _posts/ or _drafts/".into());
    if !matching_timelines.is_empty() {
      warnings.push("effective URL also matches the updates timeline prefix; Explo may include this post in the updates collection too".into());
    }
    ContentKind::Post
  } else if matching_timelines.len() == 1 {
    reasons.push(format!(
      "effective URL '{}' starts with the Explo updates timeline URL '{}'",
      page.url, matching_timelines[0].url
    ));
    ContentKind::Update
  } else if matching_timelines.len() > 1 {
    reasons.push("effective URL matches more than one visible updates timeline".into());
    warnings
      .push("multiple layout: updates pages make the Explo collection result ambiguous".into());
    ContentKind::Ambiguous
  } else if timelines.is_empty() {
    reasons.push("no visible layout: updates timeline was found".into());
    ContentKind::Page
  } else {
    reasons.push("page URL does not fall under the visible updates timeline URL".into());
    ContentKind::Page
  };

  if page.hidden {
    reasons.push(
      "front matter hidden is truthy; Explo excludes this item from visible collections".into(),
    );
  }
  if page.draft {
    reasons.push(
      "front matter draft is true; Ngwg Core excludes this item from normal site data".into(),
    );
  }
  if let Some(publish_at) = &page.publish_at {
    if !page.eligible {
      reasons.push(format!(
        "publish_at '{publish_at}' is invalid or in the future"
      ));
    }
  }
  if page.hidden || page.draft || !page.eligible {
    warnings.push("the item is not currently eligible for public Explo collections".into());
  }

  let collection = match kind {
    ContentKind::Update | ContentKind::Timeline => timeline_collection,
    ContentKind::Post => post_collection,
    ContentKind::Doc => Some("other"),
    _ => None,
  }
  .map(str::to_owned);
  Ok(Classification {
    kind,
    collection,
    reasons,
    warnings,
    visible: page.eligible && !page.hidden,
    hidden: page.hidden,
    draft: page.draft,
    publish_at: page.publish_at.clone(),
    pinned: page.pinned,
    url: Some(page.url.clone()),
  })
}

fn parse_source(
  path: &Path,
  markdown: &str,
  post_prefix: &str,
) -> Result<SourcePage, ClassificationError> {
  parse_source_with_prefixes(path, markdown, &[post_prefix])
}

fn parse_source_with_prefixes(
  path: &Path,
  markdown: &str,
  post_prefixes: &[&str],
) -> Result<SourcePage, ClassificationError> {
  let relative = path.to_string_lossy().replace('\\', "/");
  let post_dir = post_prefixes
    .iter()
    .map(|prefix| prefix.trim_matches('/'))
    .filter(|prefix| !prefix.is_empty())
    .filter(|prefix| relative.starts_with(&format!("{prefix}/")))
    .max_by_key(|prefix| prefix.len())
    .or_else(|| relative.starts_with("_drafts/").then_some("_drafts"));
  let (frontmatter, _) = parse_frontmatter(markdown)?;
  let get = |key: &str| map_get(&frontmatter, key);
  let layout = get("layout").and_then(string_value);
  let hidden = get("hidden").is_some_and(js_truthy);
  let draft = if post_dir == Some("_drafts") && get("draft").is_none() {
    true
  } else {
    get("draft").is_some_and(|value| matches!(value, Value::Bool(true)))
  };
  let publish_at = get("publish_at").and_then(string_value);
  let publish_eligible = publish_at.as_deref().is_none_or(|value| {
    if value.trim().is_empty() {
      true
    } else {
      parse_rfc3339(value).is_some_and(|timestamp| timestamp <= now_seconds())
    }
  });
  let eligible = !draft && publish_eligible;
  let pinned = get("pinned").is_some_and(js_truthy);
  let base = path
    .file_stem()
    .and_then(|value| value.to_str())
    .ok_or_else(|| {
      ClassificationError::InvalidPath("Markdown filename is not valid UTF-8".into())
    })?;
  let extension = path
    .extension()
    .and_then(|value| value.to_str())
    .unwrap_or("md");
  let without_extension = path
    .to_string_lossy()
    .strip_suffix(&format!(".{extension}"))
    .unwrap_or(&relative)
    .to_string();
  let url = if let Some(permalink) = get("permalink").and_then(string_value) {
    permalink
  } else if let Some(post_dir) = post_dir {
    let tail = relative
      .strip_prefix(&format!("{post_dir}/"))
      .unwrap_or(&relative);
    let parent = Path::new(tail).parent().unwrap_or(Path::new(""));
    let sub_path = parent
      .components()
      .filter_map(|component| match component {
        Component::Normal(value) => value.to_str(),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join("/");
    let dated_slug = filename_slug(base);
    let slug = get("slug")
      .and_then(string_value)
      .filter(|value| !value.is_empty())
      .unwrap_or(dated_slug);
    if sub_path.is_empty() {
      format!("/posts/{slug}/")
    } else {
      format!("/posts/{sub_path}/{slug}/")
    }
  } else if without_extension == "index" || without_extension.ends_with("/index") {
    let parent = Path::new(&without_extension)
      .parent()
      .unwrap_or(Path::new(""));
    if parent.as_os_str().is_empty() {
      "/".into()
    } else {
      format!("/{}/", parent.to_string_lossy().replace('\\', "/"))
    }
  } else {
    format!("/{}/", without_extension.replace('\\', "/"))
  };
  Ok(SourcePage {
    path: path.to_path_buf(),
    kind: if post_dir.is_some() {
      SourceKind::Post
    } else {
      SourceKind::Page
    },
    layout,
    url,
    hidden,
    draft,
    eligible,
    publish_at,
    pinned,
  })
}

fn filename_slug(base: &str) -> String {
  if base.len() > 11
    && base.as_bytes().get(4) == Some(&b'-')
    && base.as_bytes().get(7) == Some(&b'-')
    && base.as_bytes().get(10) == Some(&b'-')
  {
    base[11..].to_string()
  } else {
    base.to_string()
  }
}

pub(crate) fn parse_frontmatter(markdown: &str) -> Result<(Value, &str), ClassificationError> {
  let Some(after_open) = markdown.strip_prefix("---") else {
    return Ok((Value::Mapping(Default::default()), markdown));
  };
  let Some(after_newline) = after_open
    .strip_prefix("\r\n")
    .or_else(|| after_open.strip_prefix('\n'))
  else {
    return Ok((Value::Mapping(Default::default()), markdown));
  };
  let mut offset = 0;
  for line in after_newline.split_inclusive('\n') {
    let delimiter = line.trim();
    if delimiter == "---" || delimiter == "..." {
      let parsed: Value = serde_yaml::from_str(&after_newline[..offset])?;
      return Ok((parsed, &after_newline[offset + line.len()..]));
    }
    offset += line.len();
  }
  Ok((Value::Mapping(Default::default()), markdown))
}

fn map_get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
  value.as_mapping()?.get(Value::String(key.into()))
}

fn string_value(value: &Value) -> Option<String> {
  match value {
    Value::String(value) => Some(value.clone()),
    Value::Number(value) => Some(value.to_string()),
    Value::Bool(value) => Some(value.to_string()),
    _ => None,
  }
}

pub(crate) fn js_truthy(value: &Value) -> bool {
  match value {
    Value::Null => false,
    Value::Bool(value) => *value,
    Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
    Value::String(value) => !value.is_empty(),
    Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => true,
  }
}

fn effective_docs_path(project_root: &Path, ngwg: &Value) -> Result<String, ClassificationError> {
  if let Some(path) = ngwg
    .get("theme")
    .and_then(|theme| theme.get("explo"))
    .and_then(|explo| explo.get("docs"))
    .and_then(|docs| docs.get("path"))
    .and_then(Value::as_str)
  {
    return Ok(ensure_url_prefix(path));
  }
  if let Some(theme_path) = ngwg
    .get("themes")
    .and_then(|themes| themes.get("explo"))
    .and_then(Value::as_str)
  {
    let configured = Path::new(theme_path);
    if !configured.is_absolute()
      && configured
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
      // Relative theme paths are expected in project config and are allowed;
      // they are read-only and do not control any write target.
    }
    let theme_yaml = if configured.is_absolute() {
      configured.to_path_buf()
    } else {
      project_root.join(configured)
    }
    .join("theme.yaml");
    if theme_yaml.is_file() {
      let theme = read_yaml(&theme_yaml)?;
      if let Some(path) = theme
        .get("docs")
        .and_then(|docs| docs.get("path"))
        .and_then(Value::as_str)
      {
        return Ok(ensure_url_prefix(path));
      }
    }
  }
  Ok("/docs/".into())
}

fn ensure_url_prefix(path: &str) -> String {
  let path = format!("/{}/", path.trim_matches('/'));
  if path == "//" { "/".into() } else { path }
}

fn path_under_prefix(path: &Path, prefix: &str) -> bool {
  let path = path.to_string_lossy().replace('\\', "/");
  let prefix = prefix.trim_matches('/');
  !prefix.is_empty() && (path == prefix || path.starts_with(&format!("{prefix}/")))
}

fn read_yaml(path: &Path) -> Result<Value, ClassificationError> {
  let source = fs::read_to_string(path)?;
  Ok(serde_yaml::from_str(&source)?)
}

fn validate_source_relative(path: &Path) -> Result<(), ClassificationError> {
  if path.as_os_str().is_empty()
    || path.is_absolute()
    || path
      .extension()
      .and_then(|extension| extension.to_str())
      .is_none_or(|extension| !["md", "markdown"].contains(&extension))
    || path
      .components()
      .any(|component| !matches!(component, Component::Normal(_)))
  {
    return Err(ClassificationError::InvalidPath(
      "expected a source-relative Markdown path without traversal components".into(),
    ));
  }
  Ok(())
}

fn collect_markdown(
  root: &Path,
  directory: &Path,
  output: &mut Vec<PathBuf>,
) -> Result<(), ClassificationError> {
  for entry in fs::read_dir(directory)? {
    let entry = entry?;
    let file_type = entry.file_type()?;
    if file_type.is_symlink() {
      continue;
    }
    let path = entry.path();
    if file_type.is_dir() {
      collect_markdown(root, &path, output)?;
    } else if file_type.is_file()
      && path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| ["md", "markdown"].contains(&extension))
    {
      output.push(
        path
          .strip_prefix(root)
          .map_err(|_| ClassificationError::InvalidPath("source scan escaped source_dir".into()))?
          .to_path_buf(),
      );
    }
  }
  output.sort();
  Ok(())
}

fn parse_rfc3339(value: &str) -> Option<i64> {
  let text = value.trim();
  if text.len() == 10 {
    let year = text.get(0..4)?.parse::<i64>().ok()?;
    let month = text.get(5..7)?.parse::<i64>().ok()?;
    let day = text.get(8..10)?.parse::<i64>().ok()?;
    if text.as_bytes().get(4) != Some(&b'-')
      || text.as_bytes().get(7) != Some(&b'-')
      || !valid_date(year, month, day)
    {
      return None;
    }
    return Some(days_from_civil(year, month, day) * 86_400);
  }
  if text.len() < 19 {
    return None;
  }
  let year = text.get(0..4)?.parse::<i64>().ok()?;
  let month = text.get(5..7)?.parse::<i64>().ok()?;
  let day = text.get(8..10)?.parse::<i64>().ok()?;
  if text.as_bytes().get(4) != Some(&b'-') || text.as_bytes().get(7) != Some(&b'-') {
    return None;
  }
  let separator = text.as_bytes().get(10).copied()?;
  if separator != b'T' && separator != b't' && separator != b' ' {
    return None;
  }
  let hour = text.get(11..13)?.parse::<i64>().ok()?;
  let minute = text.get(14..16)?.parse::<i64>().ok()?;
  let second = text.get(17..19)?.parse::<i64>().ok()?;
  if !valid_date(year, month, day) || hour > 23 || minute > 59 || second > 60 {
    return None;
  }
  let tail = text.get(19..)?;
  let zone_start = if tail.starts_with('.') {
    let marker = tail.find(['Z', 'z', '+', '-']).unwrap_or(tail.len());
    let fraction = tail.get(1..marker)?;
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
      return None;
    }
    marker
  } else {
    0
  };
  let zone = tail.get(zone_start..)?;
  let offset = if zone.is_empty() || zone == "Z" || zone == "z" {
    0
  } else {
    let sign = if zone.starts_with('-') {
      -1
    } else if zone.starts_with('+') {
      1
    } else {
      return None;
    };
    if zone.len() != 6 || zone.as_bytes().get(3) != Some(&b':') {
      return None;
    }
    let offset_hour = zone.get(1..3)?.parse::<i64>().ok()?;
    let offset_minute = zone.get(4..6)?.parse::<i64>().ok()?;
    if offset_hour > 23 || offset_minute > 59 {
      return None;
    }
    sign * (offset_hour * 3600 + offset_minute * 60)
  };
  Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

fn valid_date(year: i64, month: i64, day: i64) -> bool {
  if !(1..=12).contains(&month) || day < 1 {
    return false;
  }
  let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
  let days_in_month = match month {
    2 if leap => 29,
    2 => 28,
    4 | 6 | 9 | 11 => 30,
    _ => 31,
  };
  day <= days_in_month
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
  let year = year - i64::from(month <= 2);
  let era = year.div_euclid(400);
  let year_of_era = year - era * 400;
  let month_prime = month + if month > 2 { -3 } else { 9 };
  let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
  let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
  era * 146_097 + day_of_era - 719_468
}

fn now_seconds() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs() as i64
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;

  fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let source = root.join("source");
    fs::create_dir_all(source.join("updates")).unwrap();
    fs::create_dir_all(source.join("_posts")).unwrap();
    fs::create_dir_all(source.join("docs")).unwrap();
    fs::create_dir_all(root.join("theme")).unwrap();
    fs::write(root.join("theme/theme.yaml"), "docs:\n  path: /docs/\n").unwrap();
    fs::write(
      root.join("ngwg.yaml"),
      "source_dir: source\nthemes:\n  explo: theme\n",
    )
    .unwrap();
    fs::write(
      source.join("updates/index.md"),
      "---\ntitle: Updates\nlayout: updates\n---\n",
    )
    .unwrap();
    fs::write(
      source.join("updates/2026-07-15-night.md"),
      "---\ntitle: Night\ndate: 2026-07-15\n---\nText\n",
    )
    .unwrap();
    fs::write(
      source.join("_posts/2026-07-03-story.md"),
      "---\ntitle: Story\ndate: 2026-07-03\ncategories: Notes\n---\nText\n",
    )
    .unwrap();
    fs::write(
      source.join("docs/chapter.md"),
      "---\ntitle: Chapter\n---\nText\n",
    )
    .unwrap();
    (temp, root, source)
  }

  #[test]
  fn identifies_timeline_update_post_and_docs_from_effective_rules() {
    let (_temp, root, source) = project();
    let update = classify(
      &root,
      &source,
      Path::new("updates/2026-07-15-night.md"),
      "---\ntitle: Night\n---\n",
    )
    .unwrap();
    assert_eq!(update.kind, ContentKind::Update);
    assert_eq!(update.url.as_deref(), Some("/updates/2026-07-15-night/"));
    let timeline = classify(
      &root,
      &source,
      Path::new("updates/index.md"),
      "---\nlayout: updates\n---\n",
    )
    .unwrap();
    assert_eq!(timeline.kind, ContentKind::Timeline);
    let post = classify(
      &root,
      &source,
      Path::new("_posts/2026-07-03-story.md"),
      "---\ntitle: Story\n---\n",
    )
    .unwrap();
    assert_eq!(post.kind, ContentKind::Post);
    assert_eq!(post.url.as_deref(), Some("/posts/story/"));
    let doc = classify(
      &root,
      &source,
      Path::new("docs/chapter.md"),
      "---\ntitle: Chapter\n---\n",
    )
    .unwrap();
    assert_eq!(doc.kind, ContentKind::Doc);
  }

  #[test]
  fn hidden_and_draft_status_are_reported_separately_from_kind() {
    let (_temp, root, source) = project();
    let hidden = classify(
      &root,
      &source,
      Path::new("updates/hidden.md"),
      "---\nhidden: true\n---\n",
    )
    .unwrap();
    assert_eq!(hidden.kind, ContentKind::Update);
    assert!(!hidden.visible);
    assert!(
      hidden
        .reasons
        .iter()
        .any(|reason| reason.contains("hidden"))
    );
    let draft = classify(
      &root,
      &source,
      Path::new("_drafts/idea.md"),
      "---\ntitle: Idea\n---\n",
    )
    .unwrap();
    assert_eq!(draft.kind, ContentKind::Post);
    assert!(draft.draft);
    assert!(!draft.visible);
  }

  #[test]
  fn post_permalink_under_updates_is_kept_as_post_and_warned() {
    let (_temp, root, source) = project();
    let result = classify(
      &root,
      &source,
      Path::new("_posts/2026-03-01-story.md"),
      "---\npermalink: /updates/story/\n---\n",
    )
    .unwrap();
    assert_eq!(result.kind, ContentKind::Post);
    assert!(!result.warnings.is_empty());
  }

  #[test]
  fn future_publish_at_is_not_currently_visible() {
    let (_temp, root, source) = project();
    let result = classify(
      &root,
      &source,
      Path::new("updates/future.md"),
      "---\npublish_at: 2099-01-01T00:00:00Z\n---\n",
    )
    .unwrap();
    assert!(!result.visible);
  }

  #[test]
  fn fractional_rfc3339_publish_at_is_parsed() {
    let (_temp, root, source) = project();
    let result = classify(
      &root,
      &source,
      Path::new("updates/future-fractional.md"),
      "---\npublish_at: 2099-01-01T00:00:00.125Z\n---\n",
    )
    .unwrap();
    assert!(!result.visible);
  }

  #[test]
  fn date_only_publish_at_uses_the_core_calendar_date_rule() {
    let (_temp, root, source) = project();
    let result = classify(
      &root,
      &source,
      Path::new("updates/past.md"),
      "---\npublish_at: 2001-01-01\n---\n",
    )
    .unwrap();
    assert!(result.visible);
  }

  fn classify_configured(
    config: &ProjectConfig,
    path: &Path,
    markdown: &str,
  ) -> Result<Classification, ClassificationError> {
    let mut paths = Vec::new();
    collect_markdown(&config.source_root, &config.source_root, &mut paths)?;
    let mut sources = std::collections::BTreeMap::new();
    for source in paths {
      let text = fs::read_to_string(config.source_root.join(&source))?;
      sources.insert(source, text);
    }
    sources.insert(path.to_owned(), markdown.to_owned());
    classify_catalog(config, &sources)?.remove(path).unwrap()
  }

  #[test]
  fn configured_collection_rules_control_layout_and_post_prefix() {
    let (_temp, root, source) = project();
    fs::write(source.join("broken.md"), "---\ntags: [\n---\n").unwrap();
    fs::write(
      source.join("updates/index.md"),
      "---\nlayout: activity-stream\n---\n",
    )
    .unwrap();
    let mut config: ProjectConfig = serde_yaml::from_str(
      "version: 1\nadapter: ngwg-explo\ncollections:\n  updates:\n    identify: { timeline_layout: activity-stream, exclude_docs: true }\n    create:\n      directory: updates\n      filename: '{date}-{slug}.md'\n      required_fields: [title]\n      defaults: { date: today }\n      attachments: '_assets/updates/{slug}'\n  posts:\n    identify: { source_prefix: articles }\n    create:\n      directory: articles\n      filename: '{date}-{slug}.md'\n      required_fields: [title]\n      defaults: { date: today }\n      attachments: '_assets/posts/{slug}'\n",
    )
    .unwrap();
    config.project_root = root.clone();
    config.source_root = source.clone();

    let update = classify_configured(
      &config,
      Path::new("updates/entry.md"),
      "---\ntitle: Entry\n---\n",
    )
    .unwrap();
    assert_eq!(update.kind, ContentKind::Update);

    let post = classify_configured(
      &config,
      Path::new("articles/story.md"),
      "---\ntitle: Story\n---\n",
    )
    .unwrap();
    assert_eq!(post.kind, ContentKind::Post);
    assert_eq!(post.collection.as_deref(), Some("posts"));
  }

  #[test]
  fn overlapping_timeline_prefixes_remain_unassigned_until_resolved() {
    let (_temp, root, source) = project();
    fs::create_dir_all(source.join("updates/inner")).unwrap();
    fs::write(
      source.join("updates/inner/index.md"),
      "---\nlayout: updates\n---\n",
    )
    .unwrap();
    let result = classify(
      &root,
      &source,
      Path::new("updates/inner/story.md"),
      "---\ntitle: Story\n---\n",
    )
    .unwrap();
    assert_eq!(result.kind, ContentKind::Ambiguous);
    assert_eq!(result.collection, None);
    assert!(
      result
        .warnings
        .iter()
        .any(|warning| warning.contains("multiple"))
    );
  }

  #[test]
  fn configured_collections_can_classify_parallel_timelines_sources_and_custom_content() {
    let (_temp, root, source) = project();
    fs::create_dir_all(source.join("news")).unwrap();
    fs::create_dir_all(source.join("articles")).unwrap();
    fs::write(
      source.join("news/index.md"),
      "---\nlayout: news-stream\n---\n",
    )
    .unwrap();
    fs::write(source.join("articles/story.md"), "---\ntitle: Story\n---\n").unwrap();
    let mut config: ProjectConfig = serde_yaml::from_str(
      "version: 1\nadapter: ngwg-explo\ncollections:\n  updates:\n    identify: { timeline_layout: updates, exclude_docs: true }\n    create: { directory: updates, filename: '{slug}.md', attachments: '_assets/updates/{slug}' }\n  news:\n    identify: { timeline_layout: news-stream, exclude_docs: true }\n    create: { directory: news, filename: '{slug}.md', attachments: '_assets/news/{slug}' }\n  posts:\n    identify: { source_prefix: _posts }\n    create: { directory: _posts, filename: '{slug}.md', attachments: '_assets/posts/{slug}' }\n  articles:\n    identify: { source_prefix: articles }\n    create: { directory: articles, filename: '{slug}.md', attachments: '_assets/articles/{slug}' }\n",
    )
    .unwrap();
    config.project_root = root;
    config.source_root = source;

    let news = classify_configured(
      &config,
      Path::new("news/story.md"),
      "---\ntitle: News\n---\n",
    )
    .unwrap();
    assert_eq!(news.collection.as_deref(), Some("news"));
    let article = classify_configured(
      &config,
      Path::new("articles/story.md"),
      "---\ntitle: Story\n---\n",
    )
    .unwrap();
    assert_eq!(article.collection.as_deref(), Some("articles"));
    let doc = classify_configured(
      &config,
      Path::new("docs/chapter.md"),
      "---\ntitle: Chapter\n---\n",
    )
    .unwrap();
    assert_eq!(doc.kind, ContentKind::Doc);
    assert_eq!(doc.collection.as_deref(), Some("other"));
  }
}
