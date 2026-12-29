//! Per-project writing rules for Ngwriter.

use serde::Deserialize;
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub enum ConfigError {
  Io(std::io::Error),
  Yaml(serde_yaml::Error),
  Invalid(String),
}

impl fmt::Display for ConfigError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Io(error) => write!(f, "{error}"),
      Self::Yaml(error) => write!(f, "{error}"),
      Self::Invalid(message) => write!(f, "{message}"),
    }
  }
}

impl Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
  fn from(error: std::io::Error) -> Self {
    Self::Io(error)
  }
}

impl From<serde_yaml::Error> for ConfigError {
  fn from(error: serde_yaml::Error) -> Self {
    Self::Yaml(error)
  }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
  pub version: u32,
  pub adapter: String,
  pub collections: BTreeMap<String, CollectionConfig>,
  #[serde(skip)]
  pub project_root: PathBuf,
  #[serde(skip)]
  pub source_root: PathBuf,
  #[serde(default)]
  pub capture: CaptureConfig,
  #[serde(default)]
  pub git: GitConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureConfig {
  #[serde(default)]
  pub default_collection: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionConfig {
  #[serde(default)]
  pub identify: IdentifyConfig,
  pub create: CreateConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentifyConfig {
  #[serde(default)]
  pub source_prefix: Option<String>,
  #[serde(default)]
  pub timeline_layout: Option<String>,
  #[serde(default)]
  pub exclude_docs: bool,
}

#[derive(Clone, Debug)]
pub struct CreateConfig {
  pub directory: String,
  pub filename: String,
  pub required_fields: Vec<String>,
  pub optional_fields: Vec<String>,
  pub defaults: BTreeMap<String, Value>,
  pub attachments: String,
}

impl CreateConfig {
  pub fn form_defaults(&self) -> BTreeMap<String, Value> {
    let mut fields = self.defaults.clone();
    materialize_today(&mut fields);
    fields
  }
}

impl<'de> Deserialize<'de> for CreateConfig {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: serde::Deserializer<'de>,
  {
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
      #[serde(default)]
      required: Vec<String>,
      #[serde(default)]
      optional: Vec<String>,
      #[serde(default)]
      defaults: BTreeMap<String, Value>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawCreate {
      directory: String,
      filename: String,
      #[serde(default)]
      fields: Fields,
      required_fields: Option<Vec<String>>,
      optional_fields: Option<Vec<String>>,
      defaults: Option<BTreeMap<String, Value>>,
      attachments: String,
    }

    let raw = RawCreate::deserialize(deserializer)?;
    Ok(Self {
      directory: raw.directory,
      filename: raw.filename,
      required_fields: raw.required_fields.unwrap_or(raw.fields.required),
      optional_fields: raw.optional_fields.unwrap_or(raw.fields.optional),
      defaults: raw.defaults.unwrap_or(raw.fields.defaults),
      attachments: raw.attachments,
    })
  }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
  pub remote: String,
  pub primary_branch: String,
  pub branch_per_document: bool,
  pub on_explicit_save: SyncPolicy,
}

impl Default for GitConfig {
  fn default() -> Self {
    Self {
      remote: "origin".into(),
      primary_branch: String::new(),
      branch_per_document: true,
      on_explicit_save: SyncPolicy::IntegrateAndPush,
    }
  }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncPolicy {
  CommitOnly,
  #[default]
  IntegrateAndPush,
}

#[derive(Clone, Debug)]
pub struct CreateDocument {
  /// Path relative to Ngwg `source_dir`.
  pub path: PathBuf,
  /// Initial front matter fields, before rendering YAML delimiters.
  pub frontmatter: BTreeMap<String, Value>,
  /// Path relative to Ngwg `source_dir`.
  pub attachments_directory: PathBuf,
  pub missing_required_fields: Vec<String>,
}

impl ProjectConfig {
  pub fn load(project_root: &Path) -> Result<Self, ConfigError> {
    let path = project_root.join("ngwriter.yaml");
    let source = fs::read_to_string(&path).map_err(|error| {
      if error.kind() == std::io::ErrorKind::NotFound {
        ConfigError::Invalid(format!(
          "Ngwriter project configuration was not found: {}",
          path.display()
        ))
      } else {
        ConfigError::Io(error)
      }
    })?;
    let mut config: Self = serde_yaml::from_str(&source)?;
    let project_root = project_root.canonicalize()?;
    if config.git.primary_branch.trim().is_empty() {
      config.git.primary_branch = detect_primary_branch(&project_root, &config.git.remote)?;
    }
    let ngwg_source = fs::read_to_string(project_root.join("ngwg.yaml"))?;
    let ngwg: Value = serde_yaml::from_str(&ngwg_source)?;
    let source_dir = ngwg
      .get("source_dir")
      .and_then(Value::as_str)
      .unwrap_or("source");
    validate_relative_dir(source_dir, "ngwg.yaml source_dir")?;
    let source_root = project_root
      .join(source_dir)
      .canonicalize()
      .map_err(|error| {
        ConfigError::Invalid(format!(
          "could not resolve Ngwg source_dir '{}': {error}",
          project_root.join(source_dir).display()
        ))
      })?;
    if !source_root.starts_with(&project_root) {
      return Err(ConfigError::Invalid(
        "Ngwg source_dir resolves outside the project root".into(),
      ));
    }
    config.project_root = project_root;
    config.source_root = source_root;
    config.validate()?;
    Ok(config)
  }

  pub fn validate(&self) -> Result<(), ConfigError> {
    if self.version != 1 {
      return Err(ConfigError::Invalid(format!(
        "unsupported ngwriter.yaml version {}; expected 1",
        self.version
      )));
    }
    if self.adapter != "ngwg-explo" {
      return Err(ConfigError::Invalid(format!(
        "unsupported site adapter {}; expected ngwg-explo",
        self.adapter
      )));
    }
    if self.collections.is_empty() {
      return Err(ConfigError::Invalid(
        "at least one content collection is required".into(),
      ));
    }
    if !self.capture.default_collection.is_empty()
      && !self
        .collections
        .contains_key(&self.capture.default_collection)
    {
      return Err(ConfigError::Invalid(format!(
        "capture.default_collection '{}' does not name a configured collection",
        self.capture.default_collection
      )));
    }
    validate_git_ref_part("git.remote", &self.git.remote)?;
    validate_git_ref(&self.git.primary_branch)?;
    if !self.git.branch_per_document {
      return Err(ConfigError::Invalid(
        "git.branch_per_document must be true for Ngwriter-managed projects".into(),
      ));
    }
    for (name, collection) in &self.collections {
      validate_name(name, "collection name")?;
      validate_relative_dir(&collection.create.directory, "create.directory")?;
      validate_filename_template(&collection.create.filename)?;
      validate_relative_template(&collection.create.attachments, "create.attachments")?;
      if let Some(layout) = &collection.identify.timeline_layout {
        validate_name(layout, "identify.timeline_layout")?;
      }
      if let Some(prefix) = &collection.identify.source_prefix {
        validate_relative_dir(prefix, "identify.source_prefix")?;
      }
      if collection.identify.timeline_layout.is_some() && !collection.identify.exclude_docs {
        return Err(ConfigError::Invalid(format!(
          "collection '{name}' uses an Explo timeline layout and must set identify.exclude_docs: true"
        )));
      }
      for field in collection
        .create
        .required_fields
        .iter()
        .chain(collection.create.optional_fields.iter())
      {
        validate_name(field, "front matter field")?;
      }
    }
    Ok(())
  }

  /// Plain pages have no creation rule. Use the project's attachment template
  /// and the stable filename stem, so title edits do not relocate images.
  pub fn page_attachments(&self, path: &Path, fields: &BTreeMap<String, Value>) -> Option<PathBuf> {
    if self.collections.contains_key("other")
      || self.collections.values().any(|rule| {
        path.starts_with(&rule.create.directory)
          || rule
            .identify
            .source_prefix
            .as_ref()
            .is_some_and(|prefix| path.starts_with(prefix))
      })
      || path.starts_with("_drafts")
    {
      return None;
    }
    let rule = self
      .collections
      .get(&self.capture.default_collection)
      .or_else(|| self.collections.values().next())?;
    let stem = path.file_stem()?.to_str()?;
    let mut values = fields
      .iter()
      .filter_map(|(key, value)| Some((key.clone(), value_to_string(value)?)))
      .collect::<BTreeMap<_, _>>();
    values.insert("collection".into(), "other".into());
    values.insert("slug".into(), stem.into());
    values.insert("title".into(), stem.into());
    render_relative_path(&rule.create.attachments, &values).ok()
  }

  pub fn source_root(&self) -> &Path {
    &self.source_root
  }

  /// Merge configured defaults with form values and render safe source-relative
  /// document and attachment paths. Missing required fields are reported for
  /// form validation instead of preventing a form from being displayed.
  pub fn create_document(
    &self,
    collection: &str,
    values: &BTreeMap<String, Value>,
  ) -> Result<CreateDocument, ConfigError> {
    let config = self
      .collections
      .get(collection)
      .ok_or_else(|| ConfigError::Invalid(format!("unknown content collection '{collection}'")))?;
    let mut frontmatter = config.create.defaults.clone();
    for (key, value) in values {
      frontmatter.insert(key.clone(), value.clone());
    }
    config.create.document_from_form(collection, frontmatter)
  }
}

impl CreateConfig {
  /// The form already contains defaults. Keep cleared fields empty.
  pub fn document_from_form(
    &self,
    collection: &str,
    mut frontmatter: BTreeMap<String, Value>,
  ) -> Result<CreateDocument, ConfigError> {
    materialize_today(&mut frontmatter);
    let title = frontmatter
      .get("title")
      .and_then(value_to_string)
      .unwrap_or_default();
    let date = frontmatter
      .get("date")
      .and_then(value_to_string)
      .unwrap_or_else(today_utc);
    let slug = frontmatter
      .get("slug")
      .and_then(value_to_string)
      .filter(|value| !value.trim().is_empty())
      .unwrap_or_else(|| {
        let generated = slugify(&title);
        if generated.is_empty() {
          "untitled".into()
        } else {
          generated
        }
      });

    let mut template_values = BTreeMap::new();
    for (key, value) in &frontmatter {
      if let Some(value) = value_to_string(value) {
        template_values.insert(key.clone(), value);
      }
    }
    template_values.insert("title".into(), title.clone());
    template_values.insert("date".into(), date);
    template_values.insert("slug".into(), slug);
    template_values.insert("collection".into(), collection.into());

    let document_template = format!("{}/{}", self.directory, self.filename);
    let path = render_relative_path(&document_template, &template_values)?;
    let attachments_directory = render_relative_path(&self.attachments, &template_values)?;
    let missing_required_fields = self
      .required_fields
      .iter()
      .filter(|field| !frontmatter.get(*field).is_some_and(has_field_value))
      .cloned()
      .collect();

    Ok(CreateDocument {
      path,
      frontmatter,
      attachments_directory,
      missing_required_fields,
    })
  }
}

fn detect_primary_branch(project_root: &Path, remote: &str) -> Result<String, ConfigError> {
  let remote_head = format!("refs/remotes/{remote}/HEAD");
  let output = Command::new("git")
    .arg("-C")
    .arg(project_root)
    .args(["symbolic-ref", "--quiet", "--short", &remote_head])
    .output()?;
  if output.status.success() {
    let reference = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if let Some(branch) = reference.strip_prefix(&format!("{remote}/"))
      && !branch.is_empty()
    {
      return Ok(branch.to_string());
    }
  }

  let output = Command::new("git")
    .arg("-C")
    .arg(project_root)
    .args(["branch", "--show-current"])
    .output()?;
  if output.status.success() {
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !branch.is_empty() {
      return Ok(branch);
    }
  }

  Err(ConfigError::Invalid(format!(
    "could not detect the primary branch; set git.primary_branch in {}",
    project_root.join("ngwriter.yaml").display()
  )))
}

fn validate_name(value: &str, label: &str) -> Result<(), ConfigError> {
  if value.trim().is_empty() || value.chars().any(char::is_control) {
    return Err(ConfigError::Invalid(format!("invalid {label}: {value:?}")));
  }
  Ok(())
}

fn validate_git_ref_part(label: &str, value: &str) -> Result<(), ConfigError> {
  if value.is_empty()
    || value.starts_with('-')
    || value.contains("..")
    || value.chars().any(|character| {
      character.is_control() || matches!(character, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    })
  {
    return Err(ConfigError::Invalid(format!("invalid {label}: {value:?}")));
  }
  Ok(())
}

fn validate_git_ref(value: &str) -> Result<(), ConfigError> {
  validate_git_ref_part("git.primary_branch", value)?;
  if value.starts_with('/') || value.ends_with('/') || value.ends_with('.') || value.contains("@{")
  {
    return Err(ConfigError::Invalid(format!(
      "invalid git.primary_branch: {value:?}"
    )));
  }
  Ok(())
}

fn validate_relative_dir(value: &str, label: &str) -> Result<(), ConfigError> {
  if value.trim().is_empty() || Path::new(value).is_absolute() {
    return Err(ConfigError::Invalid(format!(
      "{label} must be a relative path"
    )));
  }
  if Path::new(value)
    .components()
    .any(|component| !matches!(component, Component::Normal(_)))
  {
    return Err(ConfigError::Invalid(format!(
      "{label} cannot contain traversal or empty components"
    )));
  }
  Ok(())
}

fn validate_filename_template(value: &str) -> Result<(), ConfigError> {
  if value.trim().is_empty()
    || Path::new(value).is_absolute()
    || value.contains('/')
    || value.contains('\\')
  {
    return Err(ConfigError::Invalid(
      "create.filename must be a filename template without directory separators".into(),
    ));
  }
  if !value.ends_with(".md") {
    return Err(ConfigError::Invalid(
      "create.filename must end with .md".into(),
    ));
  }
  Ok(())
}

fn validate_relative_template(value: &str, label: &str) -> Result<(), ConfigError> {
  if value.trim().is_empty() || Path::new(value).is_absolute() {
    return Err(ConfigError::Invalid(format!(
      "{label} must be a relative path template"
    )));
  }
  for component in Path::new(value).components() {
    match component {
      Component::Normal(part) => {
        let text = part.to_string_lossy();
        let mut remainder = text.as_ref();
        while let Some(open) = remainder.find('{') {
          let after_open = &remainder[open + 1..];
          let Some(close) = after_open.find('}') else {
            return Err(ConfigError::Invalid(format!(
              "unclosed placeholder in {label}"
            )));
          };
          if after_open[..close].is_empty() {
            return Err(ConfigError::Invalid(format!(
              "empty placeholder in {label}"
            )));
          }
          remainder = &after_open[close + 1..];
        }
      }
      _ => {
        return Err(ConfigError::Invalid(format!(
          "{label} cannot contain traversal components"
        )));
      }
    }
  }
  Ok(())
}

fn render_relative_path(
  template: &str,
  values: &BTreeMap<String, String>,
) -> Result<PathBuf, ConfigError> {
  let mut rendered = String::with_capacity(template.len());
  let mut remaining = template;
  while let Some(open) = remaining.find('{') {
    rendered.push_str(&remaining[..open]);
    let after_open = &remaining[open + 1..];
    let close = after_open.find('}').ok_or_else(|| {
      ConfigError::Invalid(format!(
        "unclosed placeholder in path template {template:?}"
      ))
    })?;
    let key = &after_open[..close];
    let value = values.get(key).ok_or_else(|| {
      ConfigError::Invalid(format!(
        "missing '{key}' value for path template {template:?}"
      ))
    })?;
    let safe = if key == "title" {
      slugify(value)
    } else {
      safe_component(value)
    };
    if safe.is_empty() {
      return Err(ConfigError::Invalid(format!(
        "path template value '{key}' is empty after sanitizing"
      )));
    }
    rendered.push_str(&safe);
    remaining = &after_open[close + 1..];
  }
  rendered.push_str(remaining);
  let path = PathBuf::from(rendered);
  if path.is_absolute()
    || path
      .components()
      .any(|component| !matches!(component, Component::Normal(_)))
  {
    return Err(ConfigError::Invalid(
      "rendered path escaped the configured source directory".into(),
    ));
  }
  Ok(path)
}

fn safe_component(value: &str) -> String {
  value
    .chars()
    .map(|character| {
      if character.is_control() || matches!(character, '/' | '\\') {
        '-'
      } else {
        character
      }
    })
    .collect::<String>()
    .trim_matches('.')
    .to_string()
}

fn slugify(value: &str) -> String {
  let mut output = String::new();
  let mut separator = false;
  for character in value.chars() {
    if character.is_alphanumeric() || character == '_' {
      if separator && !output.is_empty() {
        output.push('-');
      }
      output.push(character.to_ascii_lowercase());
      separator = false;
    } else {
      separator = true;
    }
  }
  output.trim_matches('-').to_string()
}

fn has_field_value(value: &Value) -> bool {
  match value {
    Value::Sequence(values) => values.iter().any(has_field_value),
    Value::Mapping(values) => !values.is_empty(),
    _ => value_to_string(value).is_some_and(|text| !text.trim().is_empty()),
  }
}

fn value_to_string(value: &Value) -> Option<String> {
  match value {
    Value::String(value) => Some(value.clone()),
    Value::Number(value) => Some(value.to_string()),
    Value::Bool(value) => Some(value.to_string()),
    _ => None,
  }
}

fn materialize_today(frontmatter: &mut BTreeMap<String, Value>) {
  if frontmatter.get("date").and_then(Value::as_str) == Some("today") {
    frontmatter.insert("date".into(), Value::String(today_utc()));
  }
}

fn today_utc() -> String {
  let days = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
    / 86_400;
  let (year, month, day) = civil_from_days(days as i64);
  format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
  let z = days_since_epoch + 719_468;
  let era = z / 146_097;
  let day_of_era = z - era * 146_097;
  let year_of_era =
    (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
  let mut year = year_of_era + era * 400;
  let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
  let month_prime = (5 * day_of_year + 2) / 153;
  let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
  let month = month_prime + if month_prime < 10 { 3 } else { -9 };
  year += i64::from(month <= 2);
  (year, month, day)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample() -> ProjectConfig {
    serde_yaml::from_str(
      "version: 1\nadapter: ngwg-explo\ncollections:\n  updates:\n    identify: { timeline_layout: updates, exclude_docs: true }\n    create:\n      directory: updates\n      filename: '{date}-{slug}.md'\n      required_fields: [title, date]\n      optional_fields: [location]\n      defaults: { date: today, draft: false }\n      attachments: '_assets/updates/{slug}'\n  posts:\n    identify: { source_prefix: _posts }\n    create:\n      directory: _posts\n      filename: '{date}-{slug}.md'\n      required_fields: [title, date]\n      optional_fields: [categories, tags]\n      defaults: { date: today, draft: true }\n      attachments: '_assets/posts/{slug}'\ncapture: { default_collection: updates }\ngit: { remote: origin, primary_branch: main, branch_per_document: true, on_explicit_save: integrate_and_push }\n",
    )
    .unwrap()
  }

  #[test]
  fn validates_and_renders_paths_from_defaults_and_form_values() {
    let config = sample();
    config.validate().unwrap();
    let values = BTreeMap::from([("title".into(), Value::String("A Walk in Space".into()))]);
    let created = config.create_document("updates", &values).unwrap();
    assert!(created.path.to_string_lossy().starts_with("updates/"));
    assert!(
      created
        .path
        .to_string_lossy()
        .ends_with("-a-walk-in-space.md")
    );
    assert_eq!(created.frontmatter.get("draft"), Some(&Value::Bool(false)));
    assert!(created.missing_required_fields.is_empty());
    assert_eq!(
      created.attachments_directory,
      PathBuf::from("_assets/updates/a-walk-in-space")
    );
  }

  #[test]
  fn reports_required_fields_and_rejects_traversal() {
    let mut config = sample();
    let missing = config.create_document("posts", &BTreeMap::new()).unwrap();
    assert!(missing.missing_required_fields.contains(&"title".into()));
    assert!(!missing.missing_required_fields.contains(&"date".into()));
    let rule = &mut config.collections.get_mut("posts").unwrap().create;
    rule.required_fields.push("tags".to_owned());
    let fields = BTreeMap::from([(
      "tags".to_owned(),
      Value::Sequence(vec![Value::String("Rust".into())]),
    )]);
    let created = config.create_document("posts", &fields).unwrap();
    assert!(!created.missing_required_fields.contains(&"tags".to_owned()));
    config
      .collections
      .get_mut("posts")
      .unwrap()
      .create
      .directory = "../posts".into();
    assert!(config.validate().is_err());
  }

  #[test]
  fn default_date_is_materialized_and_can_be_overridden() {
    let config = sample();
    let values = BTreeMap::from([
      ("title".into(), Value::String("Night sky".into())),
      ("date".into(), Value::String("2026-08-09".into())),
    ]);
    let created = config.create_document("posts", &values).unwrap();
    assert_eq!(
      created.frontmatter.get("date").and_then(Value::as_str),
      Some("2026-08-09")
    );
    assert_eq!(created.frontmatter.get("draft"), Some(&Value::Bool(true)));
    let rule = &config.collections["posts"].create;
    let mut form = rule.form_defaults();
    assert_eq!(form["date"], Value::String(today_utc()));
    form.remove("date");
    form.insert("title".into(), Value::String("Night sky".into()));
    let cleared = rule.document_from_form("posts", form).unwrap();
    assert_eq!(cleared.missing_required_fields, ["date"]);
    assert!(!cleared.frontmatter.contains_key("date"));
  }

  #[test]
  fn reads_collection_fields_from_the_documented_nested_shape() {
    let config: ProjectConfig = serde_yaml::from_str(
      "version: 1\nadapter: ngwg-explo\ncollections:\n  updates:\n    create:\n      directory: dynamic\n      filename: '{date}-{slug}.md'\n      fields:\n        required: [title, date]\n        optional: [pinned]\n        defaults: { date: today, draft: false }\n      attachments: '_assets/updates/{slug}'\ngit:\n  primary_branch: main\n",
    )
    .unwrap();
    config.validate().unwrap();
    let collection = config.collections.get("updates").unwrap();
    assert_eq!(collection.create.required_fields, ["title", "date"]);
    assert_eq!(collection.create.optional_fields, ["pinned"]);
    assert_eq!(
      collection.create.defaults.get("draft"),
      Some(&Value::Bool(false))
    );
  }

  #[test]
  fn loads_the_packaged_example_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("source")).unwrap();
    fs::write(root.join("ngwg.yaml"), "source_dir: source\n").unwrap();
    let sample = include_str!("../data/ngwriter.yaml");
    fs::write(
      root.join("ngwriter.yaml"),
      format!("{sample}\n  primary_branch: main\n"),
    )
    .unwrap();
    let config = ProjectConfig::load(root).unwrap();
    assert_eq!(config.capture.default_collection, "updates");
    assert_eq!(config.git.primary_branch, "main");
    assert_eq!(
      config.source_root,
      root.join("source").canonicalize().unwrap()
    );
  }

  #[test]
  fn detects_remote_default_branch_when_configuration_omits_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("source")).unwrap();
    fs::write(root.join("ngwg.yaml"), "source_dir: source\n").unwrap();
    fs::write(
      root.join("ngwriter.yaml"),
      "version: 1\nadapter: ngwg-explo\ncollections:\n  updates:\n    create:\n      directory: updates\n      filename: '{date}-{slug}.md'\n      required_fields: [title]\n      attachments: '_assets/{slug}'\n",
    )
    .unwrap();
    Command::new("git")
      .args(["init", "--initial-branch=master", "-q"])
      .arg(root)
      .status()
      .unwrap();
    for (key, value) in [
      ("user.name", "Config Test"),
      ("user.email", "config@example.test"),
    ] {
      assert!(
        Command::new("git")
          .arg("-C")
          .arg(root)
          .args(["config", key, value])
          .status()
          .unwrap()
          .success()
      );
    }
    fs::write(root.join("source/index.md"), "Initial\n").unwrap();
    assert!(
      Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["add", "."])
        .status()
        .unwrap()
        .success()
    );
    assert!(
      Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["commit", "-qm", "initial"])
        .status()
        .unwrap()
        .success()
    );
    let remote = root.join("remote.git");
    Command::new("git")
      .args(["init", "--bare", "-q"])
      .arg(&remote)
      .status()
      .unwrap();
    Command::new("git")
      .args(["--git-dir"])
      .arg(&remote)
      .args(["symbolic-ref", "HEAD", "refs/heads/master"])
      .status()
      .unwrap();
    let add_remote = Command::new("git")
      .arg("-C")
      .arg(root)
      .args(["remote", "add", "origin"])
      .arg(&remote)
      .status()
      .unwrap();
    assert!(add_remote.success());
    let push = Command::new("git")
      .arg("-C")
      .arg(root)
      .args(["push", "-u", "origin", "master"])
      .status()
      .unwrap();
    assert!(push.success());
    let set_head = Command::new("git")
      .arg("-C")
      .arg(root)
      .args(["remote", "set-head", "origin", "master"])
      .status()
      .unwrap();
    assert!(set_head.success());

    let config = ProjectConfig::load(root).unwrap();
    assert_eq!(config.git.primary_branch, "master");
  }

  #[test]
  fn rejects_unknown_configuration_fields() {
    let result: Result<ProjectConfig, _> = serde_yaml::from_str(
      "version: 1\nadapter: ngwg-explo\ncollections:\n  updates:\n    create:\n      directory: updates\n      filename: '{date}-{slug}.md'\n      fields:\n        required: [title]\n      attachments: '_assets/{slug}'\n      typo_field: ignored?\n",
    );
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("unknown field"));
  }
}
