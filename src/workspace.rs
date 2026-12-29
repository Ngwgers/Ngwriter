use crate::ngwg_backend::{BackendError, NgwgProject};
use crate::project_config::{CreateDocument, ProjectConfig, SyncPolicy};
use crate::storage::{self, Document, Entry, Recovery, Result, StorageError, Store, TrashEntry};
use gtk::gio;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

pub use crate::ngwg_backend::{Attachment, SyncOutcome, SyncPhase, SyncState};

fn backend_error(error: BackendError) -> StorageError {
  match error {
    BackendError::Conflict(path) => StorageError::Conflict(path),
    other => StorageError::InvalidPath(other.to_string()),
  }
}

fn existing_text(project: &NgwgProject, path: &Path) -> Result<Option<String>> {
  match project.read(path) {
    Ok(doc) => Ok(Some(doc.text)),
    Err(BackendError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(backend_error(error)),
  }
}

/// Editing a title or date does not move the document or its image directory.
/// Recover the original slug from the configured filename and verify the whole
/// path against the creation rule before using it.
pub fn attachment_directory(
  config: &ProjectConfig,
  path: &Path,
  markdown: &str,
) -> Option<PathBuf> {
  let (directory, _, _) = attachment_context(config, path, markdown)?;
  Some(directory)
}

fn attachment_context<'a>(
  config: &ProjectConfig,
  path: &Path,
  markdown: &'a str,
) -> Option<(PathBuf, &'a str, Option<String>)> {
  let (fields, body) = crate::split_capture_frontmatter(markdown)?;
  let directory = config
    .collections
    .iter()
    .find_map(|(name, rule)| {
      if path.parent()? != Path::new(&rule.create.directory) {
        return None;
      }
      let created = config.create_document(name, &fields).ok()?;
      if created.path == path {
        return Some(created.attachments_directory);
      }
      if !rule.create.filename.contains("{slug}") {
        return None;
      }
      let mut original = fields.clone();
      let filename = path.file_name()?.to_str()?;
      if rule.create.filename.starts_with("{date}-")
        && let Some(date) = filename.get(..10)
        && date.bytes().enumerate().all(|(index, byte)| match index {
          4 | 7 => byte == b'-',
          _ => byte.is_ascii_digit(),
        })
      {
        original.insert("date".into(), serde_yaml::Value::String(date.into()));
      }
      let marker = "NGWRITER_SLUG";
      original.insert("slug".into(), serde_yaml::Value::String(marker.into()));
      let template = config.create_document(name, &original).ok()?;
      let (prefix, suffix) = template.path.file_name()?.to_str()?.split_once(marker)?;
      let slug = filename.strip_prefix(prefix)?.strip_suffix(suffix)?;
      original.insert("slug".into(), serde_yaml::Value::String(slug.into()));
      let verified = config.create_document(name, &original).ok()?;
      (verified.path == path).then_some(verified.attachments_directory)
    })
    .or_else(|| config.page_attachments(path, &fields))?;
  let cover = fields
    .get("cover")
    .and_then(serde_yaml::Value::as_str)
    .map(str::to_string);
  Some((directory, body, cover))
}

fn asset_filename(src: &str, expected_parent: &Path) -> Option<PathBuf> {
  let decoded = gtk::glib::Uri::unescape_bytes(&src.replace("&amp;", "&"), Some("/\\")).ok()?;
  let text = std::str::from_utf8(&decoded).ok()?;
  let link = Path::new(text.strip_prefix("./").unwrap_or(text));
  if text.chars().any(char::is_control)
    || text.contains([':', '\\'])
    || link.parent()? != expected_parent
  {
    return None;
  }
  Some(PathBuf::from(link.file_name()?))
}

fn image_filename(src: &str, expected_parent: &Path) -> Option<PathBuf> {
  let link = asset_filename(src, expected_parent)?;
  match link.extension()?.to_str()?.to_ascii_lowercase().as_str() {
    "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" => Some(PathBuf::from(link.file_name()?)),
    _ => None,
  }
}

#[derive(Clone)]
pub struct Catalog {
  pub root: PathBuf,
  pub notes: Vec<Entry>,
  pub recoveries: Vec<Recovery>,
  pub trash: Vec<TrashEntry>,
}

/// The immutable inputs to one save operation.
///
/// A request carries its project, document and read baseline instead of
/// relying on whichever document a shared editor session happened to select
/// most recently. This lets the UI queue editor and capture saves safely.
#[derive(Clone, Debug)]
pub struct SaveRequest {
  pub project: Option<PathBuf>,
  pub path: PathBuf,
  pub baseline: Option<String>,
  pub text: String,
  pub attachments: Vec<Attachment>,
}

impl SaveRequest {
  pub fn new(
    project: Option<PathBuf>,
    path: PathBuf,
    baseline: Option<String>,
    text: String,
    attachments: Vec<Attachment>,
  ) -> Self {
    Self {
      project,
      path,
      baseline,
      text,
      attachments,
    }
  }
}

pub struct Session {
  store: Store,
  project: Option<crate::ngwg_backend::NgwgProject>,
  project_config: Option<ProjectConfig>,
  path: PathBuf,
  baseline: Option<String>,
}

impl Session {
  pub fn open(data: &Path, project_root: Option<&Path>) -> Result<Self> {
    let project_config = project_root
      .map(ProjectConfig::load)
      .transpose()
      .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
    let project =
      if let (Some(project_root), Some(config)) = (project_root, project_config.as_ref()) {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        config.project_root.hash(&mut hasher);
        let worktree_root = data
          .join("git-worktrees")
          .join(format!("{:016x}", hasher.finish()));
        Some(
          crate::ngwg_backend::NgwgProject::open(
            project_root,
            &worktree_root,
            &config.git.remote,
            &config.git.primary_branch,
          )
          .map_err(|error| StorageError::InvalidPath(error.to_string()))?,
        )
      } else {
        None
      };
    let notes_root = data.join("notes");
    let state_root = data.join("state");
    let store = if let Some(config) = project_config.as_ref() {
      Store::open_for_workspace(&notes_root, &state_root, &config.project_root)?
        .with_project_trash(&config.git.remote, &config.git.primary_branch)
    } else {
      Store::open(&notes_root, &state_root)?
    };
    Ok(Self {
      store,
      project,
      project_config,
      path: storage::new_path(),
      baseline: None,
    })
  }

  pub fn catalog(&self) -> Result<Catalog> {
    let mut recoveries = Vec::new();
    for item in self.store.recoveries()? {
      // A crash between the atomic rename and removing its checkpoint is
      // harmless only after the complete snapshot was written. Pending
      // document-plus-attachment snapshots must remain recoverable.
      let disk_matches = if let Some(project) = &self.project {
        project
          .read(&item.path)
          .is_ok_and(|doc| doc.text == item.text)
      } else {
        self
          .store
          .read(&item.path)
          .is_ok_and(|doc| doc.text == item.text)
      };
      if item.snapshot_complete
        && ((item.text == item.baseline.as_deref().unwrap_or_default() && item.baseline.is_none())
          || disk_matches)
      {
        self.store.clear_checkpoint(&item.path)?;
      } else {
        recoveries.push(item);
      }
    }
    let trash = self.store.trash_entries()?;
    let notes = if let Some(project) = &self.project {
      let archived = self.store.hidden_paths()?;
      project
        .list()
        .map_err(|error| StorageError::InvalidPath(error.to_string()))?
        .into_iter()
        .filter(|document| !archived.contains(document.path.as_path()))
        .map(|document| {
          let full = project.source_root().join(&document.path);
          Entry {
            path: document.path,
            title: document.title,
            modified: std::fs::metadata(full)
              .and_then(|metadata| metadata.modified())
              .unwrap_or(std::time::UNIX_EPOCH),
          }
        })
        .collect()
    } else {
      self.store.list()?
    };
    Ok(Catalog {
      root: self
        .project
        .as_ref()
        .map_or_else(|| self.store.root().into(), |project| project.root().into()),
      notes,
      recoveries,
      trash,
    })
  }

  pub fn new_note(&mut self) {
    self.path = if self.project.is_some() {
      PathBuf::from("_posts").join(storage::new_path())
    } else {
      storage::new_path()
    };
    self.baseline = None;
  }

  /// Select a new project document path produced by the project's create rules.
  pub fn new_document(&mut self, path: PathBuf) {
    self.path = path;
    self.baseline = None;
  }

  pub fn current_path(&self) -> &Path {
    &self.path
  }

  pub fn project_config(&self) -> Option<&ProjectConfig> {
    self.project_config.as_ref()
  }

  pub fn create_document(
    &self,
    collection: &str,
    values: &BTreeMap<String, serde_yaml::Value>,
  ) -> Result<CreateDocument> {
    self
      .project_config
      .as_ref()
      .ok_or_else(|| StorageError::InvalidPath("请先使用 --project 指定 Ngwg 项目".into()))?
      .create_document(collection, values)
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }

  fn select(&mut self, doc: Document) -> Document {
    self.path = doc.path.clone();
    self.baseline = Some(doc.text.clone());
    doc
  }

  fn ensure_resolved(&self, path: &Path) -> Result<()> {
    if self
      .store
      .recoveries()?
      .iter()
      .any(|item| item.path == path)
    {
      return Err(StorageError::InvalidPath(
        "请先在管理面板中恢复未保存的版本".into(),
      ));
    }
    Ok(())
  }

  fn ensure_active(&self, path: &Path) -> Result<()> {
    if self.project.is_some() && self.store.is_trashed(path)? {
      return Err(StorageError::InvalidPath("文档已移入回收站".into()));
    }
    Ok(())
  }

  pub fn load(&mut self, path: &Path) -> Result<Document> {
    self.ensure_resolved(path)?;
    let doc = self.read(path)?;
    Ok(self.select(doc))
  }

  /// Only resolve actual Markdown images immediately inside this document's
  /// configured directory. Never turn arbitrary Markdown into filesystem paths.
  pub fn document_attachments(&self, path: &Path, markdown: &str) -> Result<Vec<Attachment>> {
    self.ensure_active(path)?;
    let (Some(project), Some(config)) = (&self.project, &self.project_config) else {
      return Ok(Vec::new());
    };
    let Some((directory, body, _)) = attachment_context(config, path, markdown) else {
      return Ok(Vec::new());
    };
    if !body.contains("![") {
      return Ok(Vec::new());
    }
    let parent = crate::relative_path(path.parent().unwrap_or(Path::new("")), &directory);
    let html = crate::preview::render_markdown(body)
      .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
    let mut seen = HashSet::new();
    let paths = crate::preview::image_sources(&html)
      .filter_map(|src| image_filename(src, &parent))
      .filter(|name| seen.insert(name.clone()))
      .map(|name| directory.join(name));
    project
      .read_attachments(path, paths, crate::preview::MAX_EMBEDDED_IMAGE_BYTES)
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }

  /// Transfers must include saved files which the preview skips, including
  /// non-image attachments and large images from a previously opened editor.
  pub fn conversion_attachments(&self, path: &Path, markdown: &str) -> Result<Vec<Attachment>> {
    self.ensure_active(path)?;
    let Some(project) = &self.project else {
      return Ok(Vec::new());
    };
    let pending = project.pending_attachments(path).map_err(backend_error)?;
    self.transfer_assets(project, path, markdown, pending)
  }

  fn transfer_assets(
    &self,
    project: &NgwgProject,
    path: &Path,
    markdown: &str,
    mut paths: BTreeSet<PathBuf>,
  ) -> Result<Vec<Attachment>> {
    if let Some(config) = &self.project_config
      && let Some((directory, body, cover)) = attachment_context(config, path, markdown)
    {
      let parent = crate::relative_path(path.parent().unwrap_or(Path::new("")), &directory);
      if let Some(cover) = cover.as_deref()
        && let Some(name) = asset_filename(cover, &parent)
      {
        paths.insert(directory.join(name));
      }
      let html = crate::preview::render_markdown(body)
        .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
      let links = html.split('<').skip(1).filter_map(|tag| {
        tag
          .strip_prefix("a href=\"")?
          .split_once('"')
          .map(|(href, _)| href)
      });
      paths.extend(
        crate::preview::image_sources(&html)
          .chain(links)
          .filter_map(|link| asset_filename(link, &parent))
          .map(|name| directory.join(name)),
      );
    }
    if paths.is_empty() {
      return Ok(Vec::new());
    }
    // The editor holds these bytes in memory while the destination is written.
    // Fail the operation as a whole rather than silently transferring a subset.
    const TRANSFER_LIMIT: usize = 128 * 1024 * 1024;
    let assets = project
      .read_attachments(path, paths.iter().cloned(), TRANSFER_LIMIT)
      .map_err(backend_error)?;
    if assets.len() != paths.len() {
      return Err(StorageError::InvalidPath(
        "附件缺失、不可读或总计超过 128 MiB".into(),
      ));
    }
    Ok(assets)
  }

  pub fn checkpoint(&self, text: &str) -> Result<()> {
    self.ensure_active(&self.path)?;
    self
      .store
      .checkpoint(&self.path, text, self.baseline.as_deref())
  }

  fn validate_request(&self, request: &SaveRequest) -> Result<()> {
    let expected_project = self
      .project
      .as_ref()
      .map(|project| project.root().to_path_buf());
    let requested_project = request
      .project
      .as_deref()
      .map(Path::canonicalize)
      .transpose()
      .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
    if requested_project != expected_project {
      return Err(StorageError::InvalidPath(
        "Save request belongs to a different Ngwg project".into(),
      ));
    }
    if expected_project.is_none() && !request.attachments.is_empty() {
      return Err(StorageError::InvalidPath(
        "Attachments require an Ngwg project".into(),
      ));
    }
    Ok(())
  }

  fn protect_archived_assets(&self, path: &Path, items: &[Attachment]) -> Result<()> {
    if !items.is_empty()
      && let Some(project) = &self.project
      && self.store.has_archived_versions(path)?
    {
      project
        .check_new_attachments(path, items)
        .map_err(|error| match error {
          BackendError::Conflict(_) => StorageError::InvalidPath("附件重名，请换个文件名".into()),
          other => backend_error(other),
        })?;
    }
    Ok(())
  }

  /// Only explicit creation may reclaim a hidden path. A delayed save from
  /// the old editor must never resurrect the archived document.
  pub fn create_request(&mut self, target: SaveRequest) -> Result<PathBuf> {
    self.create_target(target, None)
  }

  pub fn convert_request(&mut self, source: Document, target: SaveRequest) -> Result<PathBuf> {
    self.create_target(target, Some(source))
  }

  fn create_target(&mut self, target: SaveRequest, source: Option<Document>) -> Result<PathBuf> {
    self.validate_request(&target)?;
    let path = &target.path;
    if target.baseline.is_some() || target.text.is_empty() {
      return Err(StorageError::InvalidPath("新文档内容无效".into()));
    }
    let Some(project) = &self.project else {
      if source.is_some() {
        return Err(StorageError::InvalidPath("转换需要项目配置".into()));
      }
      return self.save_request(target);
    };
    let source_assets = if let Some(doc) = &source {
      self.ensure_resolved(&doc.path)?;
      if doc.path == *path || self.read(&doc.path)?.text != doc.text {
        return Err(StorageError::Conflict(doc.path.clone()));
      }
      project
        .pending_attachments(&doc.path)
        .map_err(backend_error)?
    } else {
      BTreeSet::new()
    };
    self.ensure_resolved(path)?;
    let replaced = self.store.hidden_id(path)?;
    let previous = existing_text(project, path)?;
    if let Some(text) = &previous {
      let Some(id) = &replaced else {
        return Err(StorageError::InvalidPath("目标文档已存在".into()));
      };
      self.store.verify_hidden(path, id, text)?;
    }
    project
      .check_new_attachments(path, &target.attachments)
      .map_err(backend_error)?;
    let previous_assets = project.pending_attachments(path).map_err(backend_error)?;
    let moves = (source.is_some() || replaced.is_some())
      .then(|| project.move_checkpoint().map_err(backend_error))
      .transpose()?;
    self
      .store
      .checkpoint_pending(path, &target.text, previous.as_deref())?;
    if let Err(error) = project.write(path, &target.text, previous.as_deref()) {
      self.store.clear_checkpoint(path)?;
      return Err(backend_error(error));
    }

    let result = (|| {
      // The new private branch may start at a different revision from the
      // checkout used for the first collision check.
      if !target.attachments.is_empty() {
        project
          .check_new_attachments(path, &target.attachments)
          .map_err(backend_error)?;
      }
      if !previous_assets.is_empty() {
        project
          .replace_pending_attachments(path, &BTreeSet::new())
          .map_err(backend_error)?;
      }
      project
        .write_attachments(path, &target.attachments)
        .map_err(backend_error)?;
      if let Some(doc) = &source {
        project
          .record_move(&doc.path, &doc.text, path)
          .map_err(backend_error)?;
      } else if replaced.is_some() {
        project.reuse_document(path).map_err(backend_error)?;
      }
      // Switch both paths and retire the checkpoint in one SQLite transaction.
      if let Some(doc) = &source {
        self
          .store
          .archive_project_document(doc, Some((path, replaced.as_deref())), &source_assets)
      } else {
        self.store.finish_create(path, replaced.as_deref())
      }
    })();
    if let Err(error) = result {
      // Attempt each rollback independently. Keep the recovery row if any
      // operation fails so the next launch does not conceal the failed save.
      let undo_moves = moves
        .map(|checkpoint| project.rollback_moves(checkpoint))
        .transpose();
      let undo_text = project.rollback_create(path, &target.text, previous.as_deref());
      let undo_assets = project.replace_pending_attachments(path, &previous_assets);
      undo_moves.map_err(backend_error)?;
      undo_text.map_err(backend_error)?;
      undo_assets.map_err(backend_error)?;
      self.store.clear_checkpoint(path)?;
      return Err(error);
    }
    self.path = path.clone();
    self.baseline = Some(target.text);
    Ok(target.path)
  }

  /// Save an immutable request against the project, path and baseline it was
  /// created from. The recovery record is removed only after both the body and
  /// all attachments have been persisted successfully.
  pub fn save_request(&mut self, request: SaveRequest) -> Result<PathBuf> {
    self.validate_request(&request)?;

    // Reject stale editor and capture jobs before they create a checkpoint.
    self.ensure_active(&request.path)?;
    self.protect_archived_assets(&request.path, &request.attachments)?;
    if request.baseline.is_none() && request.text.is_empty() && request.attachments.is_empty() {
      self.store.clear_checkpoint(&request.path)?;
      self.path = request.path;
      self.baseline = None;
      return Ok(self.path.clone());
    }

    if request.attachments.is_empty() {
      self
        .store
        .checkpoint(&request.path, &request.text, request.baseline.as_deref())?;
    } else {
      self
        .store
        .checkpoint_pending(&request.path, &request.text, request.baseline.as_deref())?;
    }
    let write_result = (|| {
      if let Some(project) = &self.project {
        project
          .write(&request.path, &request.text, request.baseline.as_deref())
          .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
        if !request.attachments.is_empty() {
          project
            .write_attachments(&request.path, &request.attachments)
            .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
        }
      } else {
        self
          .store
          .save(&request.path, &request.text, request.baseline.as_deref())?;
      }
      Ok::<(), StorageError>(())
    })();
    if let Err(error) = write_result {
      return Err(error);
    }
    self.store.complete_checkpoint(&request.path)?;
    self.store.clear_checkpoint(&request.path)?;
    self.path = request.path.clone();
    self.baseline = Some(request.text);
    Ok(request.path)
  }

  pub fn save(&mut self, text: String) -> Result<PathBuf> {
    self.save_request(SaveRequest::new(
      self
        .project
        .as_ref()
        .map(|project| project.root().to_path_buf()),
      self.path.clone(),
      self.baseline.clone(),
      text,
      Vec::new(),
    ))
  }

  /// Write current-document attachments to its private project worktree.
  /// This is a local operation and does not commit or contact a remote.
  pub fn save_attachments(&mut self, attachments: Vec<Attachment>) -> Result<()> {
    if attachments.is_empty() {
      return Ok(());
    }
    self.ensure_active(&self.path)?;
    self.protect_archived_assets(&self.path, &attachments)?;
    let project = self
      .project
      .as_ref()
      .ok_or_else(|| StorageError::InvalidPath("附件保存仅适用于 Ngwg 项目".into()))?;
    // Keep a pending recovery record while the attachment set is being
    // written. The body may already have been saved by a legacy caller, but
    // the document snapshot is not complete until this operation succeeds.
    let body = self.baseline.as_deref().unwrap_or_default();
    self
      .store
      .checkpoint_pending(&self.path, body, self.baseline.as_deref())?;
    let result = project
      .write_attachments(&self.path, &attachments)
      .map_err(|error| StorageError::InvalidPath(error.to_string()));
    if result.is_ok() {
      self.store.complete_checkpoint(&self.path)?;
      self.store.clear_checkpoint(&self.path)?;
    }
    result
  }

  /// Persist the explicit-save checkpoint, commit its document and attachments,
  /// then integrate and push according to the project's configured policy.
  pub fn save_and_push(
    &mut self,
    text: String,
    attachments: Vec<Attachment>,
    message: String,
  ) -> Result<SyncOutcome> {
    self.save_and_push_with_progress(text, attachments, message, |_| {})
  }

  pub fn save_and_push_with_progress(
    &mut self,
    text: String,
    attachments: Vec<Attachment>,
    message: String,
    mut on_phase: impl FnMut(SyncPhase),
  ) -> Result<SyncOutcome> {
    if self.project.is_none() {
      return Err(StorageError::InvalidPath("推送仅适用于 Ngwg 项目".into()));
    }
    on_phase(SyncPhase::Saving);
    let path = self.path.clone();
    let baseline = self.baseline.clone();
    let project_root = self
      .project
      .as_ref()
      .map(|project| project.root().to_path_buf());
    self.save_request(SaveRequest::new(
      project_root,
      path.clone(),
      baseline,
      text,
      attachments.clone(),
    ))?;
    let project = self.project.as_ref().expect("project was checked above");
    let integrate_and_push = self
      .project_config
      .as_ref()
      .is_some_and(|config| config.git.on_explicit_save == SyncPolicy::IntegrateAndPush);
    project
      .sync_document_with_progress(
        &path,
        &attachments,
        &message,
        integrate_and_push,
        &mut on_phase,
      )
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }

  pub fn save_copy(&mut self, text: String) -> Result<Document> {
    let path = storage::new_path();
    self.store.save(&path, &text, None)?;
    self.store.clear_checkpoint(&self.path)?;
    Ok(self.select(Document { path, text }))
  }

  pub fn recover(&mut self, original: &Path) -> Result<Document> {
    let item = self
      .store
      .recoveries()?
      .into_iter()
      .find(|item| item.path == original)
      .ok_or_else(|| StorageError::InvalidPath("恢复记录已处理，请刷新列表".into()))?;
    // Never overwrite a disk version, even when it matches the old baseline.
    let path = storage::new_path();
    self.store.save(&path, &item.text, None)?;
    self.store.clear_checkpoint(original)?;
    Ok(self.select(Document {
      path,
      text: item.text,
    }))
  }

  pub fn trash(&mut self, doc: Document) -> Result<bool> {
    self.ensure_resolved(&doc.path)?;
    let current = doc.path == self.path;
    if current && self.baseline.as_ref() != Some(&doc.text) {
      return Err(StorageError::Conflict(doc.path));
    }
    if let Some(project) = &self.project {
      if self.read(&doc.path)?.text != doc.text {
        return Err(StorageError::Conflict(doc.path));
      }
      let assets = project
        .pending_attachments(&doc.path)
        .map_err(backend_error)?;
      self.store.archive_project_document(&doc, None, &assets)?;
    } else {
      self.store.trash(&doc.path, &doc.text)?;
    }
    if current {
      self.new_note();
    }
    Ok(current)
  }

  pub fn read(&self, path: &Path) -> Result<Document> {
    self.ensure_active(path)?;
    if let Some(project) = &self.project {
      let document = project
        .read(path)
        .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
      Ok(Document {
        path: document.path,
        text: document.text,
      })
    } else {
      self.store.read(path)
    }
  }

  pub fn purge(&mut self, id: &str) -> Result<()> {
    self.store.purge(id)
  }

  pub fn restore(&mut self, id: &str) -> Result<Document> {
    let doc = if let Some(project) = &self.project {
      let mut snapshot = self.store.trashed_document(id)?;
      if self.store.hidden_id(&snapshot.path)?.as_deref() == Some(id) {
        self.ensure_resolved(&snapshot.path)?;
        project
          .restore_snapshot(&snapshot.path, &snapshot.text)
          .map_err(backend_error)?;
        let moves = project.move_checkpoint().map_err(backend_error)?;
        project.cancel_move(&snapshot.path).map_err(backend_error)?;
        if let Err(error) = self.store.finish_restore(id) {
          project.rollback_moves(moves).map_err(backend_error)?;
          return Err(error);
        }
      } else {
        // A later document owns this path, even when it too is in the trash.
        // A sibling keeps relative Markdown links valid without overwriting it.
        let recoveries = self.store.recoveries()?;
        let destination = storage::restored_path(&snapshot.path, |candidate| {
          Ok(
            self.store.is_trashed(candidate)?
              || recoveries.iter().any(|item| item.path == candidate)
              || existing_text(project, candidate)?.is_some(),
          )
        })?;
        let mut assets = self.transfer_assets(
          project,
          &snapshot.path,
          &snapshot.text,
          self.store.trash_assets(id)?.unwrap_or_default(),
        )?;
        if !assets.is_empty()
          && let Some(config) = &self.project_config
          && let Some(directory) = attachment_directory(config, &destination, &snapshot.text)
        {
          crate::conversion::relocate_assets(
            &snapshot.path,
            &destination,
            &directory,
            &mut snapshot.text,
            &mut assets,
          )?;
        }
        snapshot.path = self.create_request(SaveRequest::new(
          Some(project.root().to_path_buf()),
          destination,
          None,
          snapshot.text.clone(),
          assets,
        ))?;
        self.store.finish_restore(id)?;
      }
      snapshot
    } else {
      self.store.restore(id)?
    };
    Ok(self.select(doc))
  }

  pub fn git_status(&self) -> Result<String> {
    let project = self
      .project
      .as_ref()
      .ok_or_else(|| StorageError::InvalidPath("请先使用 --project 指定 Ngwg 项目".into()))?;
    project
      .git_status()
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }

  pub fn git_diff(&self, path: &Path) -> Result<String> {
    let project = self
      .project
      .as_ref()
      .ok_or_else(|| StorageError::InvalidPath("请先使用 --project 指定 Ngwg 项目".into()))?;
    project
      .git_diff(path)
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }

  pub fn git_history(&self, path: &Path) -> Result<Vec<crate::ngwg_backend::GitHistoryEntry>> {
    let project = self
      .project
      .as_ref()
      .ok_or_else(|| StorageError::InvalidPath("请先使用 --project 指定 Ngwg 项目".into()))?;
    project
      .git_history(path, 12)
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }

  pub fn git_commit(&self, path: &Path, message: &str) -> Result<()> {
    self.ensure_active(path)?;
    let project = self
      .project
      .as_ref()
      .ok_or_else(|| StorageError::InvalidPath("请先使用 --project 指定 Ngwg 项目".into()))?;
    project
      .git_commit(&[path.to_path_buf()], message)
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }
}

// A single consumer awaits each job. Only the worker owns the open connection
// while doing IO, so save, checkpoint and navigation cannot overtake each other.
#[derive(Default)]
pub struct Workspace {
  session: Option<Session>,
  data_dir: Option<PathBuf>,
  project_dir: Option<PathBuf>,
}

impl Workspace {
  pub fn at(data_dir: PathBuf, project_dir: Option<PathBuf>) -> Self {
    Self {
      session: None,
      data_dir: Some(data_dir),
      project_dir,
    }
  }

  pub fn data_dir(&self) -> &Path {
    self
      .data_dir
      .as_deref()
      .expect("workspace path is configured")
  }

  pub async fn run<T: Send + 'static>(
    &mut self,
    job: impl FnOnce(&mut Session) -> Result<T> + Send + 'static,
  ) -> std::result::Result<T, String> {
    let mut session = self.session.take();
    let data_dir = self
      .data_dir
      .clone()
      .unwrap_or_else(|| gtk::glib::user_data_dir().join("ngwriter"));
    let project_dir = self.project_dir.clone();
    let task_result = gio::spawn_blocking(move || {
      let result = (|| {
        if session.is_none() {
          session = Some(Session::open(&data_dir, project_dir.as_deref())?);
        }
        job(session.as_mut().unwrap())
      })();
      (session, result)
    })
    .await;
    let (session, result) = match task_result {
      Ok(completed) => completed,
      Err(_) => return Err("后台存储任务中断".to_owned()),
    };
    self.session = session;
    result.map_err(|error| error.to_string())
  }
}

#[cfg(test)]
mod tests {
  use super::{SaveRequest, Session};
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::process::Command;

  fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
      .arg("-C")
      .arg(root)
      .args(args)
      .output()
      .unwrap();
    assert!(
      output.status.success(),
      "{}",
      String::from_utf8_lossy(&output.stderr)
    );
  }

  #[test]
  fn saves_a_new_project_document_without_a_matching_application_notes_directory() {
    let temp = tempfile::tempdir().unwrap();
    let project_root = temp.path().join("site");
    let app_data = temp.path().join("app-data");
    fs::create_dir_all(project_root.join("source/updates")).unwrap();
    fs::write(
      project_root.join("ngwg.yaml"),
      "source_dir: source\npublic_dir: public\n",
    )
    .unwrap();
    fs::write(
      project_root.join("ngwriter.yaml"),
      "version: 1\nadapter: ngwg-explo\ncollections:\n  updates:\n    identify:\n      timeline_layout: updates\n      exclude_docs: true\n    create:\n      directory: updates\n      filename: '{date}-{slug}.md'\n      fields:\n        required: [title, date]\n      attachments: '_assets/updates/{slug}'\ncapture:\n  default_collection: updates\ngit:\n  remote: origin\n  primary_branch: main\n",
    )
    .unwrap();
    fs::write(
      project_root.join("source/updates/index.md"),
      "---\nlayout: updates\ntitle: Updates\n---\n",
    )
    .unwrap();
    Command::new("git")
      .args(["init", "--initial-branch=main", "-q"])
      .arg(&project_root)
      .status()
      .unwrap();
    git(&project_root, &["config", "user.name", "Workspace Test"]);
    git(
      &project_root,
      &["config", "user.email", "workspace@example.test"],
    );
    git(&project_root, &["add", "."]);
    git(&project_root, &["commit", "-qm", "initial"]);

    let path = PathBuf::from("updates/2026-12-26-first-note.md");
    let mut session = Session::open(&app_data, Some(&project_root)).unwrap();
    session.new_document(path.clone());
    session
      .save("---\ntitle: First note\n---\nBody\n".into())
      .unwrap();

    assert_eq!(
      session.read(&path).unwrap().text,
      "---\ntitle: First note\n---\nBody\n"
    );
    assert!(!project_root.join("source").join(&path).exists());
    assert!(!app_data.join("notes/updates").exists());

    let draft = session.read(&path).unwrap();
    let attachment = super::Attachment {
      path: "_assets/updates/first-note/图 (#).png".into(),
      bytes: vec![4, 5, 6],
    };
    session.save_attachments(vec![attachment.clone()]).unwrap();
    assert!(session.trash(draft.clone()).unwrap());
    drop(session);

    let mut session = Session::open(&app_data, Some(&project_root)).unwrap();
    let catalog = session.catalog().unwrap();
    assert!(catalog.notes.iter().all(|entry| entry.path != path));
    assert_eq!(catalog.trash.len(), 1);
    assert_eq!(catalog.trash[0].path, path);
    assert!(session.load(&path).is_err());
    assert!(session.read(&path).is_err());
    assert!(session.document_attachments(&path, &draft.text).is_err());
    session.new_document(path.clone());
    assert!(session.save("stale edit".into()).is_err());
    assert!(session.git_commit(&path, "stale commit").is_err());
    assert!(session.catalog().unwrap().recoveries.is_empty());

    let private_root = app_data
      .join("git-worktrees")
      .read_dir()
      .unwrap()
      .next()
      .unwrap()
      .unwrap()
      .path();
    let worktree = private_root
      .read_dir()
      .unwrap()
      .flatten()
      .find(|entry| entry.file_name().to_string_lossy().starts_with("doc-"))
      .unwrap()
      .path();
    fs::remove_file(worktree.join("source").join(&path)).unwrap();
    let restored = session.restore(&catalog.trash[0].id).unwrap();
    assert_eq!(restored.text, draft.text);
    assert_eq!(session.load(&path).unwrap().text, draft.text);
    assert!(session.catalog().unwrap().trash.is_empty());
    assert_eq!(
      fs::read(worktree.join("source").join(&attachment.path)).unwrap(),
      attachment.bytes
    );
    let root = worktree.join("source");
    let directory = root.join(attachment.path.parent().unwrap());
    fs::write(root.join("unrelated.png"), [1, 2, 3]).unwrap();
    fs::write(directory.join("ignored.png"), [9, 8, 7]).unwrap();
    std::os::unix::fs::symlink(root.join("unrelated.png"), directory.join("link.png")).unwrap();
    let markdown = concat!(
      "---\ntitle: Renamed\ndate: 2026-12-27\n---\n",
      "![ok](../_assets/updates/first-note/%E5%9B%BE%20%28%23%29.png)\n",
      "![repeat](../_assets/updates/first-note/%E5%9B%BE%20%28%23%29.png)\n",
      "![outside](../unrelated.png)\n",
      "![escape](../_assets/updates/first-note/%2E%2E/../../unrelated.png)\n",
      "![link](../_assets/updates/first-note/link.png)\n",
      "![missing](../_assets/updates/first-note/missing.png)\n",
      "![remote](https://example.invalid/ignored.png)\n",
      "`![code](../_assets/updates/first-note/ignored.png)`\n"
    );
    let images = session.document_attachments(&path, markdown).unwrap();
    let link = crate::materials::link(&path, &attachment.path);
    assert_eq!(
      link,
      "../_assets/updates/first-note/%E5%9B%BE%20%28%23%29.png"
    );
    let generated = format!("---\ntitle: First note\ndate: 2026-12-26\n---\n\n![图]({link})");
    assert_eq!(
      session
        .document_attachments(&path, &generated)
        .unwrap()
        .len(),
      1
    );
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].path, attachment.path);
    assert_eq!(images[0].bytes, attachment.bytes);

    // Existing project files can be trashed offline without creating a
    // worktree or modifying the user's checkout. Never hide a conflicting
    // external edit by copying the snapshot back over it.
    let index = Path::new("updates/index.md");
    let source = project_root.join("source").join(index);
    let original = session.read(index).unwrap();
    assert!(!session.trash(original.clone()).unwrap());
    assert_eq!(fs::read_to_string(&source).unwrap(), original.text);
    let id = session.catalog().unwrap().trash[0].id.clone();
    let config = project_root.join("ngwriter.yaml");
    let config_text = fs::read_to_string(&config).unwrap();
    for (key, replacement) in [
      ("remote: origin", "remote: mirror"),
      ("primary_branch: main", "primary_branch: master"),
    ] {
      fs::write(&config, config_text.replace(key, replacement)).unwrap();
      let mut other = Session::open(&app_data, Some(&project_root)).unwrap();
      assert!(other.catalog().unwrap().trash.is_empty());
      assert!(other.read(index).is_ok());
      assert!(other.restore(&id).is_err());
    }
    fs::write(&config, config_text).unwrap();
    fs::write(&source, "external edit").unwrap();
    assert!(session.restore(&id).is_err());
    let request = |path: &Path, text: &str| {
      SaveRequest::new(
        Some(project_root.clone()),
        path.into(),
        None,
        text.into(),
        Vec::new(),
      )
    };
    assert!(
      session
        .create_request(request(index, "replacement"))
        .is_err()
    );
    assert_eq!(fs::read_to_string(&source).unwrap(), "external edit");
    assert_eq!(session.catalog().unwrap().trash[0].id, id);
    fs::write(&source, &original.text).unwrap();
    assert_eq!(session.restore(&id).unwrap().text, original.text);
    assert_eq!(session.read(index).unwrap().text, original.text);

    // Explicit creation reclaims only the path. Older snapshots keep their
    // own IDs, attachments and contents even after repeated deletion.
    let pdf = super::Attachment {
      path: "_assets/updates/first-note/report.pdf".into(),
      bytes: vec![11, 12, 13],
    };
    session.load(&path).unwrap();
    session.save_attachments(vec![pdf.clone()]).unwrap();
    let with_links = format!("{generated}\n[report](../_assets/updates/first-note/report.pdf)");
    session.save(with_links.clone()).unwrap();
    drop(session);
    let mut session = Session::open(&app_data, Some(&project_root)).unwrap();
    assert_eq!(
      session
        .conversion_attachments(&path, &generated)
        .unwrap()
        .len(),
      2
    );
    assert!(session.conversion_attachments(&path, markdown).is_err());
    let with_cover = "---\ntitle: First note\ndate: 2026-12-26\ncover: ../_assets/updates/first-note/ignored.png\n---\n";
    assert_eq!(
      session
        .conversion_attachments(&path, with_cover)
        .unwrap()
        .len(),
      3
    );
    session.trash(session.read(&path).unwrap()).unwrap();
    let old_id = session.catalog().unwrap().trash[0].id.clone();
    session.create_request(request(&path, "second")).unwrap();
    let mut collision = pdf.clone();
    collision.bytes = vec![22, 33];
    assert!(session.save_attachments(vec![collision]).is_err());
    assert!(session.create_request(request(&path, "overwrite")).is_err());
    assert!(session.catalog().unwrap().recoveries.is_empty());
    assert_eq!(session.read(&path).unwrap().text, "second");
    assert!(
      session
        .conversion_attachments(&path, "second")
        .unwrap()
        .is_empty()
    );
    let second = session.read(&path).unwrap();
    session.trash(second).unwrap();
    let second_id = session.catalog().unwrap().trash[0].id.clone();
    let old = session.restore(&old_id).unwrap();
    assert_ne!(old.path, path);
    assert!(
      old
        .text
        .contains("../_assets/updates/first-note-restored/report.pdf")
    );
    assert_eq!(
      session
        .document_attachments(&old.path, &old.text)
        .unwrap()
        .len(),
      1
    );
    assert_eq!(
      session
        .conversion_attachments(&old.path, &old.text)
        .unwrap()
        .len(),
      2
    );
    assert!(session.read(&path).is_err());
    session.purge(&second_id).unwrap();
    drop(session);
    let mut session = Session::open(&app_data, Some(&project_root)).unwrap();
    assert!(session.restore(&second_id).is_err());
    assert!(session.read(&path).is_err());
    assert!(session.catalog().unwrap().trash.is_empty());
    session.create_request(request(&path, "third")).unwrap();
    assert_eq!(session.read(&path).unwrap().text, "third");

    // A failed conversion leaves the original active. A round trip can
    // reuse the previous path without discarding either archived version.
    let target = Path::new("posts/target.md");
    let third = session.read(&path).unwrap();
    assert!(
      session
        .convert_request(draft, request(target, "stale"))
        .is_err()
    );
    assert!(
      session
        .convert_request(third.clone(), request(index, "collision"))
        .is_err()
    );
    assert!(session.catalog().unwrap().trash.is_empty());
    // A failure after registering the move must undo the private document,
    // the pending asset list and the move itself.
    let trash_dir = app_data.join("state/trash");
    fs::remove_dir(&trash_dir).unwrap();
    fs::write(&trash_dir, "not a directory").unwrap();
    assert!(
      session
        .convert_request(third.clone(), request(target, "failed"))
        .is_err()
    );
    fs::remove_file(&trash_dir).unwrap();
    assert_eq!(session.read(&path).unwrap().text, third.text);
    assert!(session.read(target).is_err());
    assert!(session.catalog().unwrap().recoveries.is_empty());
    session
      .convert_request(third, request(target, "converted"))
      .unwrap();
    let catalog = session.catalog().unwrap();
    assert_eq!(catalog.trash[0].converted_to.as_deref(), Some(target));
    assert!(catalog.notes.iter().all(|entry| entry.path != path));
    assert!(session.read(&path).is_err());
    let converted = session.read(target).unwrap();
    session
      .convert_request(converted, request(&path, "back"))
      .unwrap();
    assert!(session.read(target).is_err());
    assert_eq!(session.read(&path).unwrap().text, "back");
    assert_eq!(session.catalog().unwrap().trash.len(), 2);
    assert!(session.catalog().unwrap().recoveries.is_empty());
    assert_eq!(fs::read_to_string(&source).unwrap(), original.text);
    assert!(!project_root.join("source").join(&path).exists());
    assert!(!project_root.join("source").join(target).exists());
  }

  #[test]
  fn save_request_rejects_a_different_project_identity() {
    let temp = tempfile::tempdir().unwrap();
    let other_project = temp.path().join("other-project");
    fs::create_dir_all(&other_project).unwrap();
    let mut session = Session::open(&temp.path().join("app-data"), None).unwrap();
    let error = session
      .save_request(SaveRequest::new(
        Some(other_project),
        PathBuf::from("bound.md"),
        None,
        "text".into(),
        Vec::new(),
      ))
      .unwrap_err();
    assert!(error.to_string().contains("different Ngwg project"));
  }
}
