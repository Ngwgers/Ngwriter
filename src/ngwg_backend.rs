//! Ngwg project storage and per-document Git workspaces.
//!
//! Local saves use a private linked worktree or an isolated draft while a
//! remote baseline is unavailable. Only explicit sync contacts the remote.

use serde_yaml::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

const NETWORK_GIT_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPhase {
  Saving,
  Committing,
  Fetching,
  Integrating,
  Pushing,
}

#[derive(Debug)]
pub enum BackendError {
  Io(std::io::Error),
  Config(String),
  InvalidPath(String),
  Conflict(PathBuf),
  MissingBaseline,
  Git(String),
  EmptyCommit,
}

impl fmt::Display for BackendError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Io(error) => write!(f, "{error}"),
      Self::Config(message) => write!(f, "Invalid Ngwg project: {message}"),
      Self::InvalidPath(message) => write!(f, "Invalid project path: {message}"),
      Self::Conflict(path) => write!(f, "Document changed outside Ngwriter: {}", path.display()),
      Self::MissingBaseline => write!(f, "尚未获取远端主分支，草稿已保留"),
      Self::Git(message) => write!(f, "Git operation failed: {message}"),
      Self::EmptyCommit => write!(f, "There are no document changes to commit"),
    }
  }
}

impl Error for BackendError {}

impl From<std::io::Error> for BackendError {
  fn from(error: std::io::Error) -> Self {
    Self::Io(error)
  }
}

pub type Result<T> = std::result::Result<T, BackendError>;

#[derive(Clone, Debug)]
pub struct Attachment {
  /// Destination relative to the configured `source_dir`.
  pub path: PathBuf,
  pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncState {
  Pushed,
  CommitOnly,
  PendingPush(String),
  Conflict(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncOutcome {
  pub document_path: PathBuf,
  pub branch: String,
  pub commit: Option<String>,
  pub state: SyncState,
}

#[derive(Clone, Debug)]
pub struct ProjectDocument {
  /// Path relative to the project's configured source directory.
  pub path: PathBuf,
  pub title: String,
  pub text: String,
}

#[derive(Clone, Debug)]
pub struct GitHistoryEntry {
  pub commit: String,
  pub summary: String,
}

pub struct NgwgProject {
  root: PathBuf,
  source_root: PathBuf,
  worktree_root: PathBuf,
  registry_root: PathBuf,
  remote: String,
  primary_branch: String,
}

// Moves are local until the destination is explicitly committed. Keep the
// original blob identity so a later fetch cannot silently delete new content.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct DocumentMove {
  target: PathBuf,
  original: Option<String>,
  state: MoveState,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
enum MoveState {
  Draft,
  Committed,
  // The destination was recycled and its path now belongs to another file.
  // Keep the old source branch out of integration without deleting its blob.
  Detached,
  Published,
  Restoring,
  RestoreCommitted,
}

type Moves = BTreeMap<PathBuf, DocumentMove>;

pub(crate) struct MoveCheckpoint(Moves);

fn reactivate(moves: &mut Moves, source: &Path) {
  match moves.get_mut(source) {
    Some(record) if record.state == MoveState::Published => {
      record.state = MoveState::Restoring;
    }
    Some(record)
      if matches!(
        record.state,
        MoveState::Draft | MoveState::Committed | MoveState::Detached
      ) =>
    {
      moves.remove(source);
    }
    _ => {}
  }
}

fn reuse_destination(moves: &mut Moves, path: &Path) {
  reactivate(moves, path);
  for record in moves.values_mut() {
    if record.target == path && matches!(record.state, MoveState::Draft | MoveState::Committed) {
      record.state = MoveState::Detached;
    }
  }
}

impl NgwgProject {
  /// Open a project and its app-owned worktree registry.
  pub fn open(
    root: &Path,
    worktree_root: &Path,
    remote: &str,
    primary_branch: &str,
  ) -> Result<Self> {
    let root = root
      .canonicalize()
      .map_err(|error| BackendError::Config(format!("{} ({error})", root.display())))?;
    if !root.join("ngwg.yaml").is_file() {
      return Err(BackendError::Config(
        "ngwg.yaml was not found at the project root".into(),
      ));
    }
    let config_text = fs::read_to_string(root.join("ngwg.yaml"))?;
    let config: Value = serde_yaml::from_str(&config_text)
      .map_err(|error| BackendError::Config(error.to_string()))?;
    let configured_source = config
      .get("source_dir")
      .and_then(Value::as_str)
      .unwrap_or("source");
    let source_path = Path::new(configured_source);
    if source_path.is_absolute()
      || source_path.components().any(|component| {
        matches!(
          component,
          Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
      })
    {
      return Err(BackendError::Config(
        "source_dir must be a relative directory inside the project".into(),
      ));
    }
    let source_root = root.join(source_path);
    fs::create_dir_all(&source_root)?;
    let source_root = source_root.canonicalize()?;
    if !source_root.starts_with(&root) {
      return Err(BackendError::Config(
        "source_dir resolves outside the project root".into(),
      ));
    }
    validate_git_ref(primary_branch)?;
    let git_root = git(&root, &["rev-parse", "--show-toplevel"])?;
    let git_root = PathBuf::from(String::from_utf8_lossy(&git_root.stdout).trim());
    if git_root.canonicalize()? != root {
      return Err(BackendError::Config(
        "project root is not the Git worktree root".into(),
      ));
    }
    let worktree_root = worktree_root.to_path_buf();
    fs::create_dir_all(&worktree_root)?;
    let worktree_root = worktree_root.canonicalize()?;
    // Keep state separate for each publishing target. A document path can be
    // shared by two remotes or primary branches without sharing its branch.
    let target_key = format!("{}\n{}", remote, primary_branch);
    let registry_root = worktree_root
      .join("registry")
      .join(format!("{:016x}", stable_hash_text(&target_key)));
    fs::create_dir_all(&registry_root)?;
    Ok(Self {
      root,
      source_root,
      worktree_root,
      registry_root,
      remote: remote.to_string(),
      primary_branch: primary_branch.to_string(),
    })
  }

  pub fn root(&self) -> &Path {
    &self.root
  }

  pub fn source_root(&self) -> &Path {
    &self.source_root
  }

  fn read_moves(&self) -> Result<Moves> {
    let Some(bytes) = read_optional(&self.registry_root.join("moves.yaml"))? else {
      return Ok(Moves::new());
    };
    let moves: Moves =
      serde_yaml::from_slice(&bytes).map_err(|error| BackendError::Config(error.to_string()))?;
    for (path, record) in &moves {
      validate_relative_markdown(path)?;
      validate_relative_markdown(&record.target)?;
    }
    Ok(moves)
  }

  fn write_moves(&self, old: &Moves, new: &Moves) -> Result<()> {
    if old == new {
      return Ok(());
    }
    let file = Path::new("moves.yaml");
    let bytes = read_optional(&self.registry_root.join(file))?;
    let yaml = |moves: &Moves| {
      serde_yaml::to_string(moves).map_err(|error| BackendError::Config(error.to_string()))
    };
    if bytes.as_deref() != Some(yaml(old)?.as_bytes()) && !(bytes.is_none() && old.is_empty()) {
      return Err(BackendError::Conflict(file.into()));
    }
    atomic_write(
      &self.registry_root,
      file,
      yaml(new)?.as_bytes(),
      bytes.as_deref(),
    )
  }

  pub(crate) fn move_checkpoint(&self) -> Result<MoveCheckpoint> {
    self.read_moves().map(MoveCheckpoint)
  }

  pub(crate) fn rollback_moves(&self, checkpoint: MoveCheckpoint) -> Result<()> {
    self.write_moves(&self.read_moves()?, &checkpoint.0)
  }

  fn blob_id(&self, revision: &str, path: &Path) -> Result<Option<String>> {
    let relative = self.root_relative(path)?;
    let tree = git(
      &self.root,
      &["ls-tree", "-z", revision, "--", &relative.to_string_lossy()],
    )?;
    if tree.stdout.is_empty() {
      return Ok(None);
    }
    let entry = String::from_utf8_lossy(&tree.stdout);
    let mut fields = entry.split_whitespace();
    if !matches!(fields.next(), Some("100644" | "100755")) || fields.next() != Some("blob") {
      return Err(BackendError::Conflict(path.into()));
    }
    Ok(fields.next().map(str::to_owned))
  }

  pub(crate) fn record_move(&self, source: &Path, expected: &str, target: &Path) -> Result<()> {
    if source == target || self.read(source)?.text != expected {
      return Err(BackendError::Conflict(source.into()));
    }
    self.read(target)?;
    let before = self.read_moves()?;
    let mut moves = before.clone();
    if self.existing_worktree(source)?.is_none() && self.draft_source(source)?.is_none() {
      // Pin a restorable copy even if the user's checkout advances later.
      self.write(source, expected, Some(expected))?;
    }
    let original = if before
      .get(source)
      .is_some_and(|m| matches!(m.state, MoveState::Restoring | MoveState::RestoreCommitted))
    {
      None
    } else if let Some(draft) = self.draft_source(source)? {
      let baseline = draft.parent().unwrap().join("original.md");
      if baseline.try_exists()? {
        let id = git(
          &self.root,
          &[
            "hash-object",
            "--no-filters",
            "--",
            &baseline.to_string_lossy(),
          ],
        )?;
        Some(String::from_utf8_lossy(&id.stdout).trim().to_owned())
      } else {
        None
      }
    } else {
      let base = git(
        &self.root,
        &[
          "merge-base",
          &self.document_branch(source),
          &self.primary_base_ref()?,
        ],
      )?;
      self.blob_id(String::from_utf8_lossy(&base.stdout).trim(), source)?
    };
    reuse_destination(&mut moves, target);
    // Flatten A -> B -> C so reusing B cannot redirect A's deletion to
    // an unrelated new document. A -> B -> A reactivates A above.
    for record in moves.values_mut() {
      if matches!(record.state, MoveState::Draft | MoveState::Committed) && record.target == source
      {
        record.target = target.into();
        record.state = MoveState::Draft;
      }
    }
    moves.insert(
      source.into(),
      DocumentMove {
        target: target.into(),
        original,
        state: MoveState::Draft,
      },
    );
    self.write_moves(&before, &moves)
  }

  pub(crate) fn reuse_document(&self, path: &Path) -> Result<()> {
    let before = self.read_moves()?;
    let mut moves = before.clone();
    reuse_destination(&mut moves, path);
    self.write_moves(&before, &moves)
  }

  pub(crate) fn cancel_move(&self, source: &Path) -> Result<()> {
    let before = self.read_moves()?;
    let mut moves = before.clone();
    reactivate(&mut moves, source);
    self.write_moves(&before, &moves)
  }

  fn commit_moves(&self, document: &Path) -> Result<()> {
    let before = self.read_moves()?;
    let mut moves = before.clone();
    for (path, record) in &mut moves {
      if record.state == MoveState::Draft && record.target == document {
        record.state = MoveState::Committed;
      } else if path == document && record.state == MoveState::Restoring {
        record.state = MoveState::RestoreCommitted;
      }
    }
    self.write_moves(&before, &moves)
  }

  /// Recursively list source Markdown, overlaying only the document paths
  /// owned by Ngwriter branches. A stale worktree cannot replace other files.
  pub fn list(&self) -> Result<Vec<ProjectDocument>> {
    let mut paths = Vec::new();
    collect_markdown(&self.source_root, &self.source_root, &mut paths)?;
    for registered in self.registered_documents()? {
      if registered.exists_in_worktree {
        if !paths.contains(&registered.path) {
          paths.push(registered.path);
        }
      } else {
        paths.retain(|path| path != &registered.path);
      }
    }
    paths.sort();
    paths.into_iter().map(|path| self.read(&path)).collect()
  }

  /// Pending drafts remain authoritative until their baseline is verified.
  pub fn read(&self, path: &Path) -> Result<ProjectDocument> {
    let full_path = resolve_existing(&self.document_source(path)?, path)?;
    let text = fs::read_to_string(full_path)?;
    Ok(ProjectDocument {
      path: path.to_path_buf(),
      title: extract_title(&text, path),
      text,
    })
  }

  /// Read only the requested files from the document's own source tree.
  /// Offline drafts contain just the edits, so their unchanged images can
  /// still reside in the original project. Never create or fetch a worktree.
  pub(crate) fn read_attachments(
    &self,
    document: &Path,
    paths: impl Iterator<Item = PathBuf>,
    mut remaining: usize,
  ) -> Result<Vec<Attachment>> {
    let draft = self.draft_source(document)?;
    let source = match &draft {
      Some(root) => root.clone(),
      None => self.document_source(document)?,
    };
    let mut attachments = Vec::new();
    for path in paths {
      if remaining == 0 {
        break;
      }
      validate_relative_file(&path)?;
      let mut file = source.join(&path);
      if draft.is_some() && matches!(file.try_exists(), Ok(false)) {
        file = self.source_root.join(&path);
      }
      // Comparing the entire resolved path also rejects symlinked parents.
      if file.canonicalize().ok().as_ref() != Some(&file) {
        continue;
      }
      let Ok(metadata) = file.symlink_metadata() else {
        continue;
      };
      if !metadata.is_file() || metadata.len() > remaining as u64 {
        continue;
      }
      let Ok(input) = File::open(file) else {
        continue;
      };
      let mut bytes = Vec::new();
      if input
        .take(remaining as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.is_empty()
        || bytes.len() > remaining
      {
        continue;
      }
      remaining -= bytes.len();
      attachments.push(Attachment { path, bytes });
    }
    Ok(attachments)
  }

  /// Local trash normally leaves the file in place. If a managed draft was
  /// removed externally, recreate it only inside its existing private branch.
  /// Never fetch, create a worktree, or write into the user's checkout here.
  pub fn restore_snapshot(&self, path: &Path, text: &str) -> Result<()> {
    match self.read(path) {
      Ok(current) if current.text == text => return Ok(()),
      Ok(_) => return Err(BackendError::Conflict(path.into())),
      Err(BackendError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => return Err(error),
    }
    if let Some(draft) = self.draft_source(path)? {
      return atomic_write(&draft, path, text.as_bytes(), None);
    }
    let Some(worktree) = self.existing_worktree(path)? else {
      return Err(BackendError::Config("原文件已移除，回收副本已保留".into()));
    };
    if !self.registry_path(path).is_file() {
      return Err(BackendError::Config("无法确认文档工作区".into()));
    }
    self.check_worktree(path, &worktree)?;
    let source = self.source_root_for(&worktree)?;
    atomic_write(&source, path, text.as_bytes(), None)
  }

  /// Never fetch on first edit. Compare the user's actual read baseline before
  /// registering a worktree, so a stale remote copy cannot replace their text.
  pub fn write(&self, path: &Path, text: &str, expected: Option<&str>) -> Result<()> {
    let source_root = if let Some(draft) = self.draft_source(path)? {
      draft
    } else if self.existing_worktree(path)?.is_some() {
      self.source_root_for(&self.ensure_worktree(path)?)?
    } else {
      let source = resolve_relative(&self.source_root, path)?;
      if read_optional(&source)?.as_deref() != expected.map(str::as_bytes) {
        return Err(BackendError::Conflict(path.into()));
      }
      let base = match self.startpoint(path) {
        Ok(base) => base,
        Err(BackendError::MissingBaseline) => return self.create_draft(path, text, expected),
        Err(error) => return Err(error),
      };
      if !self.matches_base(&base, path, expected)? {
        if expected.is_none() {
          return Err(BackendError::Conflict(path.into()));
        }
        return self.create_draft(path, text, expected);
      }
      self.source_root_for(&self.add_worktree(path, &base)?)?
    };
    atomic_write(
      &source_root,
      path,
      text.as_bytes(),
      expected.map(str::as_bytes),
    )
  }

  /// Persist the asset list independently of the editor, so reopening a
  /// document cannot silently omit locally saved files from its next commit.
  pub fn write_attachments(&self, document: &Path, attachments: &[Attachment]) -> Result<()> {
    if attachments.is_empty() {
      return Ok(());
    }
    let source_root = match self.draft_source(document)? {
      Some(source) => source,
      None => self.source_root_for(&self.ensure_worktree(document)?)?,
    };
    let mut pending = self.pending_attachments(document)?;
    for attachment in attachments {
      validate_relative_file(&attachment.path)?;
      if attachment.path == document {
        return Err(BackendError::InvalidPath(
          "an attachment cannot overwrite its Markdown document".into(),
        ));
      }
      let full = resolve_relative(&source_root, &attachment.path)?;
      if let Some(existing) = read_optional(&full)? {
        if existing != attachment.bytes {
          atomic_write(
            &source_root,
            &attachment.path,
            &attachment.bytes,
            Some(&existing),
          )?;
        }
      } else {
        atomic_write(&source_root, &attachment.path, &attachment.bytes, None)?;
      }
      pending.insert(attachment.path.clone());
    }
    self.replace_pending_attachments(document, &pending)
  }

  pub(crate) fn check_new_attachments(
    &self,
    path: &Path,
    attachments: &[Attachment],
  ) -> Result<()> {
    let source = self.document_source(path)?;
    let mut seen = BTreeMap::new();
    for attachment in attachments {
      let asset = &attachment.path;
      validate_relative_file(asset)?;
      if asset == path
        || seen
          .insert(asset, &attachment.bytes)
          .is_some_and(|old| old != &attachment.bytes)
        || read_optional(&resolve_relative(&source, asset)?)?
          .is_some_and(|old| old != attachment.bytes)
      {
        return Err(BackendError::Conflict(asset.clone()));
      }
    }
    Ok(())
  }

  pub(crate) fn replace_pending_attachments(
    &self,
    document: &Path,
    pending: &BTreeSet<PathBuf>,
  ) -> Result<()> {
    validate_relative_markdown(document)?;
    for path in pending {
      validate_relative_file(path)?;
      if path == document {
        return Err(BackendError::Conflict(path.clone()));
      }
    }
    let manifest = self.registry_path(document).with_extension("assets");
    if pending.is_empty() {
      if manifest.try_exists()? {
        fs::remove_file(manifest)?;
      }
      return Ok(());
    }
    let yaml = serde_yaml::to_string(&pending).map_err(|e| BackendError::Config(e.to_string()))?;
    atomic_write(
      &self.registry_root,
      Path::new(manifest.file_name().unwrap()),
      yaml.as_bytes(),
      read_optional(&manifest)?.as_deref(),
    )
  }

  pub(crate) fn pending_attachments(&self, path: &Path) -> Result<BTreeSet<PathBuf>> {
    let manifest = self.registry_path(path).with_extension("assets");
    let Some(bytes) = read_optional(&manifest)? else {
      return Ok(BTreeSet::new());
    };
    let paths: BTreeSet<PathBuf> =
      serde_yaml::from_slice(&bytes).map_err(|error| BackendError::Config(error.to_string()))?;
    for attachment in &paths {
      validate_relative_file(attachment)?;
      if attachment == path {
        return Err(BackendError::InvalidPath("附件路径与文档冲突".into()));
      }
    }
    Ok(paths)
  }

  pub(crate) fn rollback_create(
    &self,
    path: &Path,
    expected: &str,
    old: Option<&str>,
  ) -> Result<()> {
    let draft = self.draft_source(path)?;
    let source = if let Some(source) = &draft {
      source.clone()
    } else {
      let worktree = self
        .existing_worktree(path)?
        .ok_or_else(|| BackendError::Conflict(path.into()))?;
      self.check_worktree(path, &worktree)?;
      self.source_root_for(&worktree)?
    };
    if let Some(old) = old {
      return atomic_write(&source, path, old.as_bytes(), Some(expected.as_bytes()));
    }
    let file = resolve_existing(&source, path)?;
    if file != source.join(path) || fs::read(&file)? != expected.as_bytes() {
      return Err(BackendError::Conflict(path.into()));
    }
    fs::remove_file(file)?;
    Ok(())
  }

  fn draft_source(&self, path: &Path) -> Result<Option<PathBuf>> {
    validate_relative_markdown(path)?;
    let folder = self.registry_path(path).with_extension("draft");
    if !folder.try_exists()? {
      return Ok(None);
    }
    let source = folder.join("files");
    if source.canonicalize()? != source
      || fs::read_to_string(self.registry_path(path))? != path.to_string_lossy()
    {
      return Err(BackendError::Config("无法确认离线草稿路径".into()));
    }
    Ok(Some(source))
  }

  fn document_source(&self, path: &Path) -> Result<PathBuf> {
    if let Some(draft) = self.draft_source(path)? {
      return Ok(draft);
    }
    let worktree = self.existing_worktree(path)?;
    self.source_root_for(worktree.as_deref().unwrap_or(&self.root))
  }

  fn create_draft(&self, path: &Path, text: &str, expected: Option<&str>) -> Result<()> {
    let folder = tempfile::tempdir_in(&self.registry_root)?;
    let source = folder.path().join("files");
    fs::create_dir(&source)?;
    atomic_write(&source, path, text.as_bytes(), None)?;
    // Keep a distinct marker for a new file versus an existing empty document.
    let marker = if expected.is_some() {
      "original.md"
    } else {
      "new"
    };
    atomic_write(
      folder.path(),
      Path::new(marker),
      expected.unwrap_or_default().as_bytes(),
      None,
    )?;
    self.write_registry(path)?;
    fs::rename(
      folder.path(),
      self.registry_path(path).with_extension("draft"),
    )?;
    File::open(&self.registry_root)?.sync_all()?;
    Ok(())
  }

  /// A draft without a confirmed baseline is not a Git branch. Move it into
  /// a verified private worktree only after checking the original bytes.
  fn promote_draft(
    &self,
    path: &Path,
    draft: &Path,
    attachments: &BTreeSet<PathBuf>,
  ) -> Result<()> {
    let folder = draft.parent().unwrap();
    let baseline = if folder.join("new").try_exists()?
      || self
        .read_moves()?
        .get(path)
        .is_some_and(|m| m.state == MoveState::Restoring)
    {
      None
    } else {
      Some(fs::read_to_string(folder.join("original.md"))?)
    };
    let base = self.startpoint(path)?;
    if !self.matches_base(&base, path, baseline.as_deref())? {
      return Err(BackendError::Conflict(path.into()));
    }
    let worktree = self.ensure_worktree(path)?;
    let source = self.source_root_for(&worktree)?;
    for asset in attachments {
      let bytes = fs::read(resolve_relative(draft, asset)?)?;
      match read_optional(&resolve_relative(&source, asset)?)? {
        Some(existing) if existing == bytes => {}
        Some(_) => return Err(BackendError::Conflict(asset.clone())),
        None => atomic_write(&source, asset, &bytes, None)?,
      }
    }
    let bytes = fs::read(resolve_existing(draft, path)?)?;
    if read_optional(&resolve_relative(&source, path)?)?.as_ref() != Some(&bytes) {
      atomic_write(
        &source,
        path,
        &bytes,
        baseline.as_deref().map(str::as_bytes),
      )?;
    }
    // A commit failure after this hand-off still leaves all edits and the
    // pending attachment list available to another explicit save.
    let retired = tempfile::tempdir_in(&self.registry_root)?;
    fs::rename(folder, retired.path().join("saved"))?;
    File::open(&self.registry_root)?.sync_all()?;
    Ok(())
  }

  /// Commit the current branch snapshot, then integrate and push if configured.
  /// Failures after the local commit are returned as a retryable SyncState.
  pub fn sync_document(
    &self,
    path: &Path,
    attachments: &[Attachment],
    message: &str,
    integrate_and_push: bool,
  ) -> Result<SyncOutcome> {
    self.sync_document_with_progress(path, attachments, message, integrate_and_push, |_| {})
  }

  pub fn sync_document_with_progress(
    &self,
    path: &Path,
    attachments: &[Attachment],
    message: &str,
    integrate_and_push: bool,
    mut on_phase: impl FnMut(SyncPhase),
  ) -> Result<SyncOutcome> {
    if message.trim().is_empty() {
      return Err(BackendError::Git("commit message cannot be empty".into()));
    }
    self.write_attachments(path, attachments)?;
    let branch = self.document_branch(path);
    let mut fetched = None;
    if let Some(draft) = self.draft_source(path)? {
      let pending = self.pending_attachments(path)?;
      let prepare = (|| {
        if integrate_and_push {
          on_phase(SyncPhase::Fetching);
          fetched = Some(self.fetch_primary(&self.root)?);
        }
        self.promote_draft(path, &draft, &pending)
      })();
      if let Err(error) = prepare {
        if !integrate_and_push {
          return Err(error);
        }
        let state = match error {
          BackendError::Conflict(_) => SyncState::Conflict(error.to_string()),
          _ => SyncState::PendingPush(error.to_string()),
        };
        return Ok(SyncOutcome {
          document_path: path.into(),
          branch,
          commit: None,
          state,
        });
      }
    }
    let worktree = self.ensure_worktree(path)?;
    on_phase(SyncPhase::Committing);
    let commit = self.commit_document(&worktree, &[path.to_owned()], message)?;

    if !integrate_and_push {
      return Ok(SyncOutcome {
        document_path: path.to_path_buf(),
        branch,
        commit,
        state: SyncState::CommitOnly,
      });
    }

    let outcome = match self.integrate_and_push(&worktree, &branch, fetched, &mut on_phase) {
      Ok(()) => SyncState::Pushed,
      Err(IntegrationError::Conflict(message)) => SyncState::Conflict(message),
      Err(IntegrationError::Retryable(message)) => SyncState::PendingPush(message),
    };
    Ok(SyncOutcome {
      document_path: path.to_path_buf(),
      branch,
      commit,
      state: outcome,
    })
  }

  /// Display primary branch state plus unintegrated per-document branches.
  pub fn git_status(&self) -> Result<String> {
    let branch = self.current_branch(&self.root)?;
    let status = git(&self.root, &["status", "--short"])?;
    let mut output = format!("主分支：{branch}\n");
    let status_text = String::from_utf8_lossy(&status.stdout);
    if status_text.trim().is_empty() {
      output.push_str("主工作区干净");
    } else {
      output.push_str(status_text.trim());
    }
    let moves = self.read_moves()?;
    let mut drafts = 0;
    let mut pending = 0;
    for item in self.registered_documents()? {
      if !item.exists_in_worktree
        || moves
          .get(&item.path)
          .is_some_and(|m| m.state != MoveState::RestoreCommitted)
      {
        continue;
      }
      if self.draft_source(&item.path)?.is_some() {
        drafts += 1;
      } else if self
        .branch_has_commits(&self.document_branch(&item.path))
        .unwrap_or(false)
      {
        pending += 1;
      }
    }
    output.push_str(&format!("\nNgwriter 文档分支：{pending} 个待集成"));
    if drafts > 0 {
      output.push_str(&format!("\n离线草稿：{drafts} 篇待核对"));
    }
    Ok(output)
  }

  pub fn git_diff(&self, path: &Path) -> Result<String> {
    let moves = self.read_moves()?;
    let mut diff = String::new();
    for (source, record) in &moves {
      if matches!(record.state, MoveState::Draft | MoveState::Committed) && record.target == path {
        diff.push_str(&format!(
          "rename from {}\nrename to {}\n",
          source.display(),
          path.display()
        ));
      }
    }
    diff.push_str(&self.document_diff(path)?);
    Ok(diff)
  }

  fn document_diff(&self, path: &Path) -> Result<String> {
    if let Some(draft) = self.draft_source(path)? {
      let folder = draft.parent().unwrap();
      let baseline = if folder.join("new").try_exists()? {
        "/dev/null"
      } else {
        "original.md"
      };
      let file = resolve_existing(&draft, path)?;
      let relative = file
        .strip_prefix(folder)
        .map_err(|_| BackendError::InvalidPath("草稿路径无效".into()))?;
      let diff = command(
        folder,
        &[
          "diff",
          "--no-index",
          "--",
          baseline,
          &relative.to_string_lossy(),
        ],
      )?;
      if !matches!(diff.status.code(), Some(0 | 1)) {
        return Err(git_error(diff));
      }
      return Ok(String::from_utf8_lossy(&diff.stdout).into_owned());
    }
    let worktree = self.existing_worktree(path)?;
    let Some(worktree) = worktree else {
      return Ok(String::new());
    };
    let relative = self.root_relative(path)?.to_string_lossy().into_owned();
    let branch = self.document_branch(path);
    let primary_ref = self.primary_base_ref()?;
    let range = format!("{primary_ref}...{branch}");
    let committed = git(&worktree, &["diff", &range, "--", &relative])?;
    let uncommitted = git(&worktree, &["diff", "HEAD", "--", &relative])?;
    let mut result = String::from_utf8_lossy(&committed.stdout).into_owned();
    result.push_str(&String::from_utf8_lossy(&uncommitted.stdout));
    Ok(result)
  }

  pub fn git_history(&self, path: &Path, limit: usize) -> Result<Vec<GitHistoryEntry>> {
    let worktree = self.existing_worktree(path)?;
    let root = worktree.as_deref().unwrap_or(&self.root);
    let relative = self.root_relative(path)?.to_string_lossy().into_owned();
    let limit = limit.max(1).to_string();
    let output = git(
      root,
      &["log", "--format=%H%x09%s", "-n", &limit, "--", &relative],
    )?;
    Ok(
      String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
          let (commit, summary) = line.split_once('\t')?;
          Some(GitHistoryEntry {
            commit: commit.to_string(),
            summary: summary.to_string(),
          })
        })
        .collect(),
    )
  }

  pub fn document_branch(&self, path: &Path) -> String {
    branch_for(&self.remote, &self.primary_branch, path)
  }

  /// Commit a selected document on its private branch without integrating it.
  pub fn git_commit(&self, paths: &[PathBuf], message: &str) -> Result<()> {
    let Some(path) = paths.first() else {
      return Err(BackendError::EmptyCommit);
    };
    if let Some(draft) = self.draft_source(path)? {
      self.promote_draft(path, &draft, &self.pending_attachments(path)?)?;
    }
    let worktree = self.ensure_worktree(path)?;
    self.commit_document(&worktree, paths, message)?;
    Ok(())
  }

  fn commit_document(
    &self,
    worktree: &Path,
    paths: &[PathBuf],
    message: &str,
  ) -> Result<Option<String>> {
    let document = &paths[0];
    let pending = self.pending_attachments(document)?;
    let mut owned = paths.to_vec();
    owned.extend(pending.iter().cloned());
    let commit = self.commit_paths(worktree, &owned, message)?;
    self.commit_moves(document)?;
    if !pending.is_empty() {
      fs::remove_file(self.registry_path(document).with_extension("assets"))?;
    }
    Ok(commit)
  }

  fn commit_paths(
    &self,
    worktree: &Path,
    paths: &[PathBuf],
    message: &str,
  ) -> Result<Option<String>> {
    if paths.is_empty() {
      return Err(BackendError::EmptyCommit);
    }
    let mut args = vec!["add", "-f", "--"];
    let owned: Vec<String> = paths
      .iter()
      .map(|path| {
        self
          .root_relative_source(path)
          .map(|path| path.to_string_lossy().into_owned())
      })
      .collect::<Result<_>>()?;
    args.extend(owned.iter().map(String::as_str));
    git(worktree, &args)?;
    let mut diff_args = vec!["diff", "--cached", "--quiet", "--"];
    diff_args.extend(owned.iter().map(String::as_str));
    let staged = command(worktree, &diff_args)?;
    if staged.status.success() {
      return Ok(None);
    }
    if staged.status.code() != Some(1) {
      return Err(git_error(staged));
    }
    let mut commit_args = vec!["commit", "--only", "-m", message, "--"];
    commit_args.extend(owned.iter().map(String::as_str));
    git(worktree, &commit_args)?;
    let commit = git(worktree, &["rev-parse", "HEAD"])?;
    Ok(Some(
      String::from_utf8_lossy(&commit.stdout).trim().to_string(),
    ))
  }

  fn integrate_and_push(
    &self,
    document_worktree: &Path,
    branch: &str,
    fetched: Option<String>,
    on_phase: &mut impl FnMut(SyncPhase),
  ) -> std::result::Result<(), IntegrationError> {
    let remote_ref = if let Some(fetched) = fetched {
      fetched
    } else {
      on_phase(SyncPhase::Fetching);
      self
        .fetch_primary(document_worktree)
        .map_err(|error| IntegrationError::Retryable(error.to_string()))?
    };

    on_phase(SyncPhase::Integrating);
    let moves = self.read_moves()?;
    let integration = self.ensure_integration_worktree(&remote_ref, &moves)?;
    let status = command(&integration, &["status", "--porcelain"])
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
    if !status.stdout.is_empty() {
      return Err(IntegrationError::Retryable(
        "Ngwriter 的集成工作区有未提交修改；文档分支已保留，请先检查该工作区".into(),
      ));
    }

    let integration_head = git(&integration, &["rev-parse", "HEAD"])
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
    let integration_head = String::from_utf8_lossy(&integration_head.stdout)
      .trim()
      .to_string();
    let remote_head = git(&integration, &["rev-parse", &remote_ref])
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
    let remote_head = String::from_utf8_lossy(&remote_head.stdout)
      .trim()
      .to_string();
    if !self
      .is_ancestor(&integration, &integration_head, &remote_head)
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?
    {
      if !self
        .is_ancestor(&integration, &remote_head, &integration_head)
        .map_err(|error| IntegrationError::Retryable(error.to_string()))?
      {
        return Err(IntegrationError::Retryable(
          "Ngwriter 集成工作区与远端主分支分叉；文档分支已保留，请重试以创建新的集成工作区".into(),
        ));
      }
    } else if integration_head != remote_head {
      let update = command(&integration, &["merge", "--ff-only", &remote_ref])
        .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
      if !update.status.success() {
        return Err(IntegrationError::Retryable(format!(
          "无法快进 Ngwriter 集成工作区到远端主分支：{}",
          command_message(&update)
        )));
      }
    }

    self.restore_moved_paths(&integration, &moves)?;
    let documents = self
      .registered_documents()
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
    let mut branches = Vec::new();
    for document in documents {
      let path = &document.path;
      if moves
        .get(path)
        .is_some_and(|m| m.state != MoveState::RestoreCommitted)
      {
        continue;
      }
      if self
        .draft_source(path)
        .map_err(|error| IntegrationError::Retryable(error.to_string()))?
        .is_some()
      {
        continue;
      }
      // If a local-only project later gains a remote, its original local
      // commits must already be upstream before we can merge its branches.
      let marker = self.registry_path(path).with_extension("local-base");
      if let Some(base) =
        read_optional(&marker).map_err(|error| IntegrationError::Retryable(error.to_string()))?
      {
        let base = String::from_utf8_lossy(&base);
        if !base.bytes().all(|byte| byte.is_ascii_hexdigit())
          || !self
            .is_ancestor(&integration, &base, &remote_ref)
            .map_err(|error| IntegrationError::Retryable(error.to_string()))?
        {
          return Err(IntegrationError::Conflict(format!(
            "文档包含未同步的本地历史：{}",
            path.display()
          )));
        }
      }
      branches.push(self.document_branch(path));
    }
    branches.sort();
    branches.dedup();
    if !branches.iter().any(|candidate| candidate == branch) {
      branches.push(branch.to_string());
    }

    for document_branch in branches {
      let branch_ref = format!("refs/heads/{document_branch}");
      if !command(
        &integration,
        &["show-ref", "--verify", "--quiet", &branch_ref],
      )
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?
      .status
      .success()
      {
        continue;
      }
      if self
        .is_ancestor(&integration, &document_branch, &remote_ref)
        .map_err(|error| IntegrationError::Retryable(error.to_string()))?
      {
        continue;
      }
      let integration_head = git(&integration, &["rev-parse", "HEAD"])
        .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
      let integration_head = String::from_utf8_lossy(&integration_head.stdout)
        .trim()
        .to_string();
      if self
        .is_ancestor(&integration, &document_branch, &integration_head)
        .map_err(|error| IntegrationError::Retryable(error.to_string()))?
      {
        continue;
      }
      let merge = command(
        &integration,
        &["merge", "--no-ff", "--no-commit", &document_branch],
      )
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
      if !merge.status.success() {
        let reason = command_message(&merge);
        let _ = command(&integration, &["merge", "--abort"]);
        return Err(IntegrationError::Conflict(format!(
          "文档分支无法合并到主分支：{reason}"
        )));
      }
      let message = format!("Merge Ngwriter document branch {document_branch}");
      if let Err(error) = git(&integration, &["commit", "--no-edit", "-m", &message]) {
        // Abort only the in-progress merge. Never reset the integration
        // worktree: a failed commit must leave enough state for a retry or
        // for the user to inspect the failure.
        let abort = command(&integration, &["merge", "--abort"]);
        let detail =
          if abort.is_err() || !abort.as_ref().is_ok_and(|output| output.status.success()) {
            format!("{error}; merge abort also failed, inspect the integration worktree")
          } else {
            error.to_string()
          };
        return Err(IntegrationError::Retryable(detail));
      }
    }

    self.remove_moved_paths(&integration, &moves)?;
    let destination = format!("HEAD:refs/heads/{}", self.primary_branch);
    on_phase(SyncPhase::Pushing);
    network_git(&integration, &["push", "--", &self.remote, &destination])
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
    let pushed_head = git(&integration, &["rev-parse", "HEAD"])
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
    let pushed_head = String::from_utf8_lossy(&pushed_head.stdout)
      .trim()
      .to_string();
    git(&self.root, &["update-ref", &remote_ref, &pushed_head])
      .map_err(|error| IntegrationError::Retryable(error.to_string()))?;
    if moves.values().any(|record| {
      matches!(
        record.state,
        MoveState::Committed | MoveState::RestoreCommitted
      )
    }) {
      let mut updated = moves.clone();
      updated.retain(|_, record| {
        if record.state == MoveState::Committed {
          record.state = MoveState::Published;
        }
        record.state != MoveState::RestoreCommitted
      });
      self.write_moves(&moves, &updated)?;
    }
    self.cleanup_integration_worktrees();
    Ok(())
  }

  // A restored document may still be on a branch that is an ancestor of the
  // published deletion. Reintroduce its committed blob before merging edits.
  fn restore_moved_paths(&self, integration: &Path, moves: &Moves) -> Result<()> {
    for (path, record) in moves {
      if record.state != MoveState::RestoreCommitted {
        continue;
      }
      let branch = self.document_branch(path);
      let desired = self
        .blob_id(&branch, path)?
        .ok_or_else(|| BackendError::Conflict(path.clone()))?;
      let head = self.integration_head(integration)?;
      if let Some(current) = self.blob_id(&head, path)? {
        if current != desired {
          return Err(BackendError::Conflict(path.clone()));
        }
        continue;
      }
      let relative = self.root_relative(path)?;
      let relative = relative.to_string_lossy();
      git(
        integration,
        &[
          "restore",
          "--source",
          &branch,
          "--staged",
          "--worktree",
          "--",
          &relative,
        ],
      )?;
      git(
        integration,
        &[
          "commit",
          "--only",
          "-m",
          "Restore Ngwriter document",
          "--",
          &relative,
        ],
      )?;
    }
    Ok(())
  }

  fn integration_head(&self, integration: &Path) -> Result<String> {
    let head = git(integration, &["rev-parse", "HEAD"])?;
    Ok(String::from_utf8_lossy(&head.stdout).trim().to_owned())
  }

  fn remove_moved_paths(&self, integration: &Path, moves: &Moves) -> Result<()> {
    let mut paths = Vec::new();
    for (path, record) in moves {
      if record.state != MoveState::Committed {
        continue;
      }
      let head = self.integration_head(integration)?;
      let target = &record.target;
      let converted = self.blob_id(&head, target)?;
      if converted.is_none() || converted != self.blob_id(&self.document_branch(target), target)? {
        return Err(BackendError::Conflict(target.into()));
      }
      let current = self.blob_id(&head, path)?;
      if current.is_none() {
        continue;
      }
      if current != record.original {
        return Err(BackendError::Conflict(path.clone()));
      }
      paths.push(self.root_relative(path)?.to_string_lossy().into_owned());
    }
    if !paths.is_empty() {
      let mut args = vec!["rm", "--"];
      args.extend(paths.iter().map(String::as_str));
      git(integration, &args)?;
      git(
        integration,
        &["commit", "-m", "Remove converted Ngwriter documents"],
      )?;
    }
    Ok(())
  }

  fn ensure_integration_worktree(&self, startpoint: &str, moves: &Moves) -> Result<PathBuf> {
    let commit = git(&self.root, &["rev-parse", "--verify", startpoint])?;
    let commit = String::from_utf8_lossy(&commit.stdout).trim().to_string();
    // A failed push can leave a detached commit containing deletions. Never
    // retry it after a move was cancelled or a different destination selected.
    let suffix = if moves.is_empty() {
      String::new()
    } else {
      let mut key = format!("{moves:?}");
      for (path, record) in moves {
        if record.state == MoveState::RestoreCommitted {
          key.push_str(&self.startpoint(path)?);
        }
      }
      format!("-{:016x}", stable_hash_text(&key))
    };
    let worktree = self.worktree_root.join(format!(
      "integration-{}{suffix}",
      &commit[..commit.len().min(16)]
    ));
    if worktree.is_dir() {
      let git_root = git(&worktree, &["rev-parse", "--show-toplevel"])?;
      let common_dir = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
      if PathBuf::from(String::from_utf8_lossy(&git_root.stdout).trim()).canonicalize()? != worktree
        || self.root == worktree
        || git(&worktree, &common_dir)?.stdout != git(&self.root, &common_dir)?.stdout
        || !self.current_branch(&worktree)?.is_empty()
      {
        return Err(BackendError::Config(
          "integration worktree path belongs to another repository".into(),
        ));
      }
      return Ok(worktree);
    }
    if worktree.exists() {
      return Err(BackendError::Config(
        "integration worktree path exists but is not a Git worktree".into(),
      ));
    }
    let output = command(
      &self.root,
      &[
        "worktree",
        "add",
        "--detach",
        &worktree.to_string_lossy(),
        startpoint,
      ],
    )?;
    if !output.status.success() {
      return Err(git_error(output));
    }
    Ok(worktree)
  }

  fn integration_remote_ref(&self) -> String {
    let key = format!("{}\n{}", self.remote, self.primary_branch);
    format!(
      "refs/remotes/ngwriter-primary/{:016x}",
      stable_hash_text(&key)
    )
  }

  fn cleanup_integration_worktrees(&self) {
    let Ok(entries) = fs::read_dir(&self.worktree_root) else {
      return;
    };
    for entry in entries.flatten() {
      let path = entry.path();
      if !entry
        .file_name()
        .to_string_lossy()
        .starts_with("integration-")
        || !entry.file_type().is_ok_and(|file_type| file_type.is_dir())
      {
        continue;
      }
      let Ok(status) = command(&path, &["status", "--porcelain"]) else {
        continue;
      };
      if !status.status.success() || !status.stdout.is_empty() {
        continue;
      }
      let _ = command(&self.root, &["worktree", "remove", &path.to_string_lossy()]);
    }
  }

  fn check_worktree(&self, path: &Path, worktree: &Path) -> Result<()> {
    let common_dir = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let git_root = git(worktree, &["rev-parse", "--show-toplevel"])?;
    if PathBuf::from(String::from_utf8_lossy(&git_root.stdout).trim()).canonicalize()? != worktree
      || worktree == self.root
      || git(worktree, &common_dir)?.stdout != git(&self.root, &common_dir)?.stdout
      || self.current_branch(worktree)? != self.document_branch(path)
    {
      return Err(BackendError::Config("无法确认文档工作区".into()));
    }
    Ok(())
  }

  fn ensure_worktree(&self, path: &Path) -> Result<PathBuf> {
    validate_relative_markdown(path)?;
    let worktree = self.worktree_path(path);
    if worktree.is_dir() {
      self.check_worktree(path, &worktree)?;
      self.write_registry(path)?;
      return Ok(worktree);
    }
    if worktree.exists() {
      return Err(BackendError::Config(
        "document worktree path exists but is not a Git worktree".into(),
      ));
    }
    self.add_worktree(path, &self.startpoint(path)?)
  }

  fn startpoint(&self, path: &Path) -> Result<String> {
    let branch = format!("refs/heads/{}", self.document_branch(path));
    let reference = if command(&self.root, &["show-ref", "--verify", "--quiet", &branch])?
      .status
      .success()
    {
      branch
    } else {
      self.primary_base_ref()?
    };
    let commit = git(
      &self.root,
      &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )?;
    Ok(String::from_utf8_lossy(&commit.stdout).trim().to_owned())
  }

  fn matches_base(&self, commit: &str, path: &Path, expected: Option<&str>) -> Result<bool> {
    let relative = self.root_relative(path)?.to_string_lossy().into_owned();
    let entry = git(&self.root, &["ls-tree", "-z", commit, "--", &relative])?;
    if entry.stdout.is_empty() {
      return Ok(expected.is_none());
    }
    let Some(expected) = expected else {
      return Ok(false);
    };
    let blob = git(
      &self.root,
      &["cat-file", "blob", &format!("{commit}:{relative}")],
    )?;
    Ok(blob.stdout == expected.as_bytes())
  }

  fn add_worktree(&self, path: &Path, primary_startpoint: &str) -> Result<PathBuf> {
    let branch = self.document_branch(path);
    let worktree = self.worktree_path(path);
    let branch_ref = format!("refs/heads/{branch}");
    let branch_exists = command(
      &self.root,
      &["show-ref", "--verify", "--quiet", &branch_ref],
    )?
    .status
    .success();
    if !branch_exists && git(&self.root, &["remote"])?.stdout.is_empty() {
      let marker = self.registry_path(path).with_extension("local-base");
      atomic_write(
        &self.registry_root,
        Path::new(marker.file_name().unwrap()),
        primary_startpoint.as_bytes(),
        read_optional(&marker)?.as_deref(),
      )?;
    }
    let output = if branch_exists {
      command(
        &self.root,
        &[
          "-c",
          "core.hooksPath=/dev/null",
          "worktree",
          "add",
          &worktree.to_string_lossy(),
          &branch,
        ],
      )?
    } else {
      command(
        &self.root,
        &[
          "-c",
          "core.hooksPath=/dev/null",
          "worktree",
          "add",
          "-b",
          &branch,
          &worktree.to_string_lossy(),
          primary_startpoint,
        ],
      )?
    };
    if !output.status.success() {
      return Err(git_error(output));
    }
    self.write_registry(path)?;
    Ok(worktree)
  }

  fn primary_base_ref(&self) -> Result<String> {
    if git(&self.root, &["remote"])?.stdout.is_empty() {
      return Ok(format!("refs/heads/{}", self.primary_branch));
    }
    let remote_ref = self.integration_remote_ref();
    if command(
      &self.root,
      &["show-ref", "--verify", "--quiet", &remote_ref],
    )?
    .status
    .success()
    {
      return Ok(remote_ref);
    }
    // Existing projects may have a normal remote-tracking ref from before the
    // target-specific integration ref was introduced. It is safe as a read
    // baseline, but the local primary branch is deliberately excluded.
    let tracking_ref = format!("refs/remotes/{}/{}", self.remote, self.primary_branch);
    if command(
      &self.root,
      &["show-ref", "--verify", "--quiet", &tracking_ref],
    )?
    .status
    .success()
    {
      return Ok(tracking_ref);
    }
    Err(BackendError::MissingBaseline)
  }

  fn fetch_primary(&self, cwd: &Path) -> Result<String> {
    let remote_ref = self.integration_remote_ref();
    let refspec = format!("+refs/heads/{}:{remote_ref}", self.primary_branch);
    git(cwd, &["remote", "get-url", &self.remote])?;
    network_git(cwd, &["fetch", "--no-tags", "--", &self.remote, &refspec])?;
    Ok(remote_ref)
  }

  fn existing_worktree(&self, path: &Path) -> Result<Option<PathBuf>> {
    validate_relative_markdown(path)?;
    let worktree = self.worktree_path(path);
    if !worktree.is_dir() {
      return Ok(None);
    }
    let registry = self.registry_path(path);
    if registry.is_file() {
      let registered = fs::read_to_string(registry)?;
      if registered.trim() != path.to_string_lossy() {
        return Err(BackendError::Config(
          "document branch hash collision".into(),
        ));
      }
    }
    Ok(Some(worktree))
  }

  fn registered_documents(&self) -> Result<Vec<RegisteredDocument>> {
    let mut documents = Vec::new();
    for entry in fs::read_dir(&self.registry_root)? {
      let entry = entry?;
      if entry.path().extension().and_then(|ext| ext.to_str()) != Some("path") {
        continue;
      }
      let path = PathBuf::from(fs::read_to_string(entry.path())?.trim());
      validate_relative_markdown(&path)?;
      let source_root = self.document_source(&path)?;
      documents.push(RegisteredDocument {
        exists_in_worktree: source_root.join(&path).is_file(),
        path,
      });
    }
    Ok(documents)
  }

  fn write_registry(&self, path: &Path) -> Result<()> {
    let registry = self.registry_path(path);
    if let Some(parent) = registry.parent() {
      fs::create_dir_all(parent)?;
    }
    let bytes = path.to_string_lossy().as_bytes().to_vec();
    if registry.is_file() {
      if fs::read(&registry)? != bytes {
        return Err(BackendError::Config(
          "document branch hash collision".into(),
        ));
      }
      return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(&self.registry_root)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file
      .persist(&registry)
      .map_err(|error| BackendError::Io(error.error))?;
    File::open(&self.registry_root)?.sync_all()?;
    Ok(())
  }

  fn branch_has_commits(&self, branch: &str) -> Result<bool> {
    // Once an integration fetch has happened, compare against the exact
    // remote-tracking ref used by the integration worktree. This avoids
    // reporting a document as pending after a successful push merely because
    // the user's local primary branch was not advanced.
    let fetched_ref = self.integration_remote_ref();
    let primary_ref = if command(
      &self.root,
      &["show-ref", "--verify", "--quiet", &fetched_ref],
    )?
    .status
    .success()
    {
      fetched_ref
    } else {
      self.primary_base_ref()?
    };
    let output = command(
      &self.root,
      &["rev-list", "--count", &format!("{primary_ref}..{branch}")],
    )?;
    if !output.status.success() {
      return Ok(false);
    }
    Ok(
      String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .unwrap_or(0)
        > 0,
    )
  }

  fn is_ancestor(&self, cwd: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = command(cwd, &["merge-base", "--is-ancestor", ancestor, descendant])?;
    match output.status.code() {
      Some(0) => Ok(true),
      Some(1) => Ok(false),
      _ => Err(git_error(output)),
    }
  }

  fn current_branch(&self, cwd: &Path) -> Result<String> {
    let output = git(cwd, &["branch", "--show-current"])?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
  }

  fn source_root_for(&self, worktree: &Path) -> Result<PathBuf> {
    let relative = self
      .source_root
      .strip_prefix(&self.root)
      .map_err(|_| BackendError::Config("source_dir is outside project".into()))?;
    Ok(worktree.join(relative))
  }

  fn root_relative(&self, path: &Path) -> Result<PathBuf> {
    resolve_relative(&self.source_root, path)?;
    Ok(
      self
        .source_root
        .strip_prefix(&self.root)
        .map_err(|_| BackendError::InvalidPath("source_dir is outside project".into()))?
        .join(path),
    )
  }

  fn root_relative_source(&self, path: &Path) -> Result<PathBuf> {
    resolve_relative(&self.source_root, path)?;
    Ok(
      self
        .source_root
        .strip_prefix(&self.root)
        .map_err(|_| BackendError::InvalidPath("source_dir is outside project".into()))?
        .join(path),
    )
  }

  fn worktree_path(&self, path: &Path) -> PathBuf {
    self.worktree_root.join(format!(
      "doc-{:016x}",
      stable_hash_target(&self.remote, &self.primary_branch, path)
    ))
  }

  fn registry_path(&self, path: &Path) -> PathBuf {
    self.registry_root.join(format!(
      "{:016x}.path",
      stable_hash_target(&self.remote, &self.primary_branch, path)
    ))
  }
}

struct RegisteredDocument {
  path: PathBuf,
  exists_in_worktree: bool,
}

enum IntegrationError {
  Retryable(String),
  Conflict(String),
}

impl From<BackendError> for IntegrationError {
  fn from(error: BackendError) -> Self {
    match error {
      BackendError::Conflict(_) => Self::Conflict(error.to_string()),
      _ => Self::Retryable(error.to_string()),
    }
  }
}

fn validate_git_ref(branch: &str) -> Result<()> {
  let output = command(Path::new("."), &["check-ref-format", "--branch", branch])?;
  if output.status.success() {
    Ok(())
  } else {
    Err(BackendError::Config(format!(
      "invalid primary branch '{branch}'"
    )))
  }
}

fn branch_for(remote: &str, primary_branch: &str, path: &Path) -> String {
  format!(
    "ngwriter/document/{:016x}",
    stable_hash_target(remote, primary_branch, path)
  )
}

fn stable_hash_target(remote: &str, primary_branch: &str, path: &Path) -> u64 {
  let key = format!("{}\n{}\n{}", remote, primary_branch, path.to_string_lossy());
  stable_hash_text(&key)
}

fn stable_hash_text(text: &str) -> u64 {
  text
    .as_bytes()
    .iter()
    .fold(0xcbf29ce484222325u64, |hash, byte| {
      (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

fn validate_relative_markdown(path: &Path) -> Result<()> {
  validate_relative_file(path)?;
  if path.extension().and_then(|extension| extension.to_str()) != Some("md") {
    return Err(BackendError::InvalidPath(
      "expected a relative .md path".into(),
    ));
  }
  Ok(())
}

fn validate_relative_file(path: &Path) -> Result<()> {
  if path.as_os_str().is_empty()
    || path.is_absolute()
    || path
      .components()
      .any(|component| !matches!(component, Component::Normal(_)))
  {
    return Err(BackendError::InvalidPath(
      "expected a relative path without traversal components".into(),
    ));
  }
  Ok(())
}

fn resolve_relative(root: &Path, path: &Path) -> Result<PathBuf> {
  validate_relative_file(path)?;
  let candidate = root.join(path);
  if candidate.exists() {
    let metadata = fs::symlink_metadata(&candidate)?;
    if metadata.file_type().is_symlink() {
      return Err(BackendError::InvalidPath(
        "symlink paths are not supported".into(),
      ));
    }
    let canonical = candidate.canonicalize()?;
    if !canonical.starts_with(root) {
      return Err(BackendError::InvalidPath(
        "path resolves outside source_dir".into(),
      ));
    }
    return Ok(canonical);
  }
  let parent = candidate
    .parent()
    .ok_or_else(|| BackendError::InvalidPath("path has no parent directory".into()))?;
  let mut existing = parent;
  while !existing.exists() {
    existing = existing
      .parent()
      .ok_or_else(|| BackendError::InvalidPath("path has no existing parent".into()))?;
  }
  let canonical = existing.canonicalize()?;
  if !canonical.starts_with(root) {
    return Err(BackendError::InvalidPath(
      "parent resolves outside source_dir".into(),
    ));
  }
  Ok(candidate)
}

fn resolve_existing(root: &Path, path: &Path) -> Result<PathBuf> {
  validate_relative_markdown(path)?;
  let full = root.join(path);
  let metadata = fs::symlink_metadata(&full)?;
  if metadata.file_type().is_symlink() || !metadata.is_file() {
    return Err(BackendError::InvalidPath(
      "document must be a regular Markdown file".into(),
    ));
  }
  let full = full.canonicalize()?;
  if !full.starts_with(root) {
    return Err(BackendError::InvalidPath(
      "document resolves outside source_dir".into(),
    ));
  }
  Ok(full)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
  match fs::read(path) {
    Ok(bytes) => Ok(Some(bytes)),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error.into()),
  }
}

fn atomic_write(root: &Path, path: &Path, bytes: &[u8], expected: Option<&[u8]>) -> Result<()> {
  let full_path = resolve_relative(root, path)?;
  let current = fs::read(&full_path).ok();
  if current.as_deref() != expected {
    return Err(BackendError::Conflict(path.into()));
  }
  let parent = full_path
    .parent()
    .ok_or_else(|| BackendError::InvalidPath("a file needs a parent directory".into()))?;
  fs::create_dir_all(parent)?;
  let canonical_parent = parent.canonicalize()?;
  if !canonical_parent.starts_with(root) {
    return Err(BackendError::InvalidPath(
      "parent resolves outside source_dir".into(),
    ));
  }
  let mut temporary = tempfile::NamedTempFile::new_in(&canonical_parent)?;
  if expected.is_some() {
    let metadata = fs::symlink_metadata(&full_path)?;
    if metadata.file_type().is_symlink() {
      return Err(BackendError::InvalidPath(
        "symlink files are not writable".into(),
      ));
    }
    temporary
      .as_file()
      .set_permissions(metadata.permissions())?;
  }
  temporary.write_all(bytes)?;
  temporary.as_file().sync_all()?;
  let recheck = fs::read(&full_path).ok();
  if recheck.as_deref() != expected {
    return Err(BackendError::Conflict(path.into()));
  }
  if expected.is_some() {
    temporary
      .persist(&full_path)
      .map_err(|error| BackendError::Io(error.error))?;
  } else {
    temporary
      .persist_noclobber(&full_path)
      .map_err(|error| BackendError::Io(error.error))?;
  }
  File::open(parent)?.sync_all()?;
  Ok(())
}

fn collect_markdown(root: &Path, directory: &Path, output: &mut Vec<PathBuf>) -> Result<()> {
  for entry in fs::read_dir(directory)? {
    let entry = entry?;
    let metadata = entry.file_type()?;
    if metadata.is_symlink() {
      continue;
    }
    let path = entry.path();
    if metadata.is_dir() {
      collect_markdown(root, &path, output)?;
    } else if metadata.is_file()
      && path.extension().and_then(|extension| extension.to_str()) == Some("md")
    {
      output.push(
        path
          .strip_prefix(root)
          .map_err(|_| BackendError::InvalidPath("scan escaped source_dir".into()))?
          .to_path_buf(),
      );
    }
  }
  Ok(())
}

fn extract_title(text: &str, path: &Path) -> String {
  if let Some((header, _)) = frontmatter(text)
    && let Ok(value) = serde_yaml::from_str::<Value>(header)
    && let Some(title) = value.get("title").and_then(Value::as_str)
    && !title.trim().is_empty()
  {
    return title.trim().to_string();
  }
  let body = frontmatter(text).map_or(text, |(_, body)| body);
  if let Some(heading) = body.lines().find_map(|line| {
    let heading = line.trim().trim_start_matches('#').trim();
    (!heading.is_empty() && line.trim_start().starts_with('#')).then_some(heading)
  }) {
    return heading.to_string();
  }
  path
    .file_stem()
    .and_then(|name| name.to_str())
    .unwrap_or("Untitled")
    .to_string()
}

fn frontmatter(text: &str) -> Option<(&str, &str)> {
  let text = text.strip_prefix("---")?;
  let text = text
    .strip_prefix("\r\n")
    .or_else(|| text.strip_prefix('\n'))?;
  for (index, line) in text.split_inclusive('\n').enumerate() {
    if matches!(line.trim(), "---" | "...") {
      let header_end = text
        .split_inclusive('\n')
        .take(index)
        .map(str::len)
        .sum::<usize>();
      return Some((&text[..header_end], &text[header_end + line.len()..]));
    }
  }
  None
}

fn command(cwd: &Path, args: &[&str]) -> Result<Output> {
  Command::new("git")
    .env("GIT_NO_LAZY_FETCH", "1")
    .env("GIT_LFS_SKIP_SMUDGE", "1")
    .env("GIT_LITERAL_PATHSPECS", "1")
    .arg("-C")
    .arg(cwd)
    .args(args)
    .output()
    .map_err(Into::into)
}

fn network_git(cwd: &Path, args: &[&str]) -> Result<Output> {
  let timeout = format!("{}s", NETWORK_GIT_TIMEOUT.as_secs());
  let output = Command::new("timeout")
    .args(["--signal=TERM", "--kill-after=5s", &timeout, "git", "-C"])
    .arg(cwd)
    .args(args)
    .env("GIT_TERMINAL_PROMPT", "0")
    .output()?;
  if output.status.code() == Some(124) {
    return Err(BackendError::Git(format!(
      "Git 网络操作超时（{} 秒）",
      NETWORK_GIT_TIMEOUT.as_secs()
    )));
  }
  if output.status.success() {
    Ok(output)
  } else {
    Err(git_error(output))
  }
}

fn git(cwd: &Path, args: &[&str]) -> Result<Output> {
  let output = command(cwd, args)?;
  if output.status.success() {
    Ok(output)
  } else {
    Err(git_error(output))
  }
}

fn git_error(output: Output) -> BackendError {
  BackendError::Git(command_message(&output))
}

fn command_message(output: &Output) -> String {
  let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
  let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
  if stderr.is_empty() { stdout } else { stderr }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;

  struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    remote: PathBuf,
    worktrees: PathBuf,
  }

  impl Fixture {
    fn open(&self) -> NgwgProject {
      NgwgProject::open(&self.root, &self.worktrees, "origin", "main").unwrap()
    }
  }

  fn git_at(root: &Path, args: &[&str]) {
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

  fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let remote = temp.path().join("remote.git");
    let worktrees = temp.path().join("ngwriter-state/worktrees");
    fs::create_dir_all(&root).unwrap();
    Command::new("git")
      .args(["init", "--bare", "-q"])
      .arg(&remote)
      .status()
      .unwrap();
    Command::new("git")
      .arg("--git-dir")
      .arg(&remote)
      .args(["symbolic-ref", "HEAD", "refs/heads/main"])
      .status()
      .unwrap();
    Command::new("git")
      .args(["init", "--initial-branch=main", "-q"])
      .arg(&root)
      .status()
      .unwrap();
    git_at(&root, &["config", "user.name", "Backend Test"]);
    git_at(&root, &["config", "user.email", "backend@example.test"]);
    fs::create_dir_all(root.join("source/_posts")).unwrap();
    fs::create_dir_all(root.join("source/updates")).unwrap();
    fs::write(
      root.join("ngwg.yaml"),
      "source_dir: source\npublic_dir: public\n",
    )
    .unwrap();
    fs::write(
      root.join("source/_posts/hello.md"),
      "---\ntitle: Hello\n---\nOriginal\n",
    )
    .unwrap();
    fs::write(
      root.join("source/updates/index.md"),
      "---\nlayout: updates\ntitle: Updates\n---\n",
    )
    .unwrap();
    git_at(&root, &["add", "."]);
    git_at(&root, &["commit", "-qm", "initial"]);
    git_at(
      &root,
      &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git_at(&root, &["push", "-u", "origin", "main"]);
    Fixture {
      _temp: temp,
      root,
      remote,
      worktrees,
    }
  }

  #[test]
  fn conversion_waits_for_explicit_save_then_moves_and_can_reuse_source() {
    let fixture = fixture();
    let source = Path::new("_posts/hello.md");
    let target = Path::new("updates/converted.md");
    let other = Path::new("other.md");
    let project = fixture.open();
    let original = project.read(source).unwrap().text;
    project.write(target, "Converted", None).unwrap();
    project.record_move(source, &original, target).unwrap();
    let project = fixture.open();
    project.write(other, "Other", None).unwrap();
    let sync = |path| {
      assert_eq!(
        project
          .sync_document(path, &[], "Save", true)
          .unwrap()
          .state,
        SyncState::Pushed
      );
    };
    let remote = |path: &str| {
      let output = command(&fixture.remote, &["show", &format!("main:source/{path}")]).unwrap();
      output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap())
    };
    sync(other);
    assert_eq!(remote("_posts/hello.md"), Some(original.clone()));
    assert_eq!(remote("updates/converted.md"), None);
    sync(target);
    assert_eq!(remote("_posts/hello.md"), None);
    assert_eq!(remote("updates/converted.md").as_deref(), Some("Converted"));
    project
      .write(source, "Replacement", Some(&original))
      .unwrap();
    project.cancel_move(source).unwrap();
    sync(other);
    assert_eq!(remote("_posts/hello.md"), None);
    sync(source);
    assert_eq!(remote("_posts/hello.md").as_deref(), Some("Replacement"));
    assert_eq!(
      fs::read_to_string(fixture.root.join("source/_posts/hello.md")).unwrap(),
      original
    );
    assert!(
      git(&fixture.root, &["status", "--porcelain"])
        .unwrap()
        .stdout
        .is_empty()
    );
  }

  #[test]
  fn offline_conversion_chain_only_publishes_its_final_destination() {
    let fixture = fixture();
    git_at(
      &fixture.root,
      &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    let project = fixture.open();
    let source = Path::new("_posts/hello.md");
    let middle = Path::new("updates/intermediate.md");
    let target = Path::new("pages/final.md");
    let original = project.read(source).unwrap().text;
    project.write(middle, "Intermediate", None).unwrap();
    project.record_move(source, &original, middle).unwrap();
    project.write(target, "Final", None).unwrap();
    project.record_move(middle, "Intermediate", target).unwrap();
    let result = project.sync_document(target, &[], "Move", true).unwrap();
    assert_eq!(result.state, SyncState::Pushed);
    assert!(git(&fixture.remote, &["show", "main:source/_posts/hello.md"]).is_err());
    assert!(
      git(
        &fixture.remote,
        &["show", "main:source/updates/intermediate.md"]
      )
      .is_err()
    );
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/pages/final.md"])
        .unwrap()
        .stdout,
      b"Final"
    );
    project.cancel_move(source).unwrap();
    let result = project.sync_document(source, &[], "Restore", true).unwrap();
    assert_eq!(result.state, SyncState::Pushed);
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/_posts/hello.md"])
        .unwrap()
        .stdout,
      original.as_bytes()
    );
  }

  #[test]
  fn cancelling_after_failed_push_never_retries_the_deletion() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture();
    let project = fixture.open();
    let source = Path::new("_posts/hello.md");
    let target = Path::new("updates/new.md");
    let original = project.read(source).unwrap().text;
    project.write(target, "New", None).unwrap();
    project.record_move(source, &original, target).unwrap();
    let hook = fixture.remote.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let result = project.sync_document(target, &[], "Move", true).unwrap();
    assert!(matches!(result.state, SyncState::PendingPush(_)));
    fs::remove_file(hook).unwrap();
    project.cancel_move(source).unwrap();
    let result = project.sync_document(target, &[], "Retry", true).unwrap();
    assert_eq!(result.state, SyncState::Pushed);
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/_posts/hello.md"])
        .unwrap()
        .stdout,
      original.as_bytes()
    );
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/updates/new.md"])
        .unwrap()
        .stdout,
      b"New"
    );
  }

  #[test]
  fn conversion_refuses_to_remove_an_updated_remote_source() {
    let fixture = fixture();
    let project = fixture.open();
    let source = Path::new("_posts/hello.md");
    let target = Path::new("converted.md");
    let original = project.read(source).unwrap().text;
    project.write(target, "Converted", None).unwrap();
    project.record_move(source, &original, target).unwrap();
    fs::write(
      fixture.root.join("source/_posts/hello.md"),
      "External change",
    )
    .unwrap();
    git_at(&fixture.root, &["commit", "-am", "External change"]);
    git_at(&fixture.root, &["push", "origin", "main"]);
    let result = project.sync_document(target, &[], "Convert", true).unwrap();
    assert!(matches!(result.state, SyncState::Conflict(_)));
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/_posts/hello.md"])
        .unwrap()
        .stdout,
      b"External change"
    );
    assert!(git(&fixture.remote, &["show", "main:source/converted.md"]).is_err());
  }

  #[test]
  fn local_save_uses_private_branch_and_catalog_overlays_only_that_document() {
    let fixture = fixture();
    // Simulate an unavailable remote before a document branch exists.
    fs::rename(&fixture.remote, fixture.remote.with_extension("offline")).unwrap();
    let project = fixture.open();
    let path = Path::new("_posts/hello.md");
    let original = project.read(path).unwrap();
    project
      .write(
        path,
        "---\ntitle: Updated\n---\nLocal draft\n",
        Some(&original.text),
      )
      .unwrap();
    let local = project.read(path).unwrap();
    assert!(local.text.contains("Local draft"));
    assert!(
      fs::read_to_string(fixture.root.join("source/_posts/hello.md"))
        .unwrap()
        .contains("Original")
    );
    assert_eq!(
      project
        .list()
        .unwrap()
        .iter()
        .find(|doc| doc.path == path)
        .unwrap()
        .text,
      local.text
    );
    assert!(
      project.document_branch(path) != project.document_branch(Path::new("updates/today.md"))
    );
  }

  #[test]
  fn uncached_drafts_survive_restart_and_sync_their_original_attachments() {
    let fixture = fixture();
    git_at(
      &fixture.root,
      &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    let offline = fixture.remote.with_extension("offline");
    fs::rename(&fixture.remote, &offline).unwrap();
    let project = fixture.open();
    let existing = Path::new("_posts/hello.md");
    let original = project.read(existing).unwrap().text;
    let new = Path::new("updates/uncached.md");
    project
      .write(existing, "New body", Some(&original))
      .unwrap();
    project.write(new, "Local post", None).unwrap();
    assert!(!project.worktree_path(existing).exists());
    assert!(!project.worktree_path(new).exists());
    let asset = Attachment {
      path: "_assets/image.png".into(),
      bytes: vec![1, 2, 3],
    };
    project
      .write_attachments(existing, std::slice::from_ref(&asset))
      .unwrap();
    assert!(matches!(
      project
        .sync_document(existing, &[], "Try offline", true)
        .unwrap()
        .state,
      SyncState::PendingPush(_)
    ));
    drop(project);

    let project = fixture.open();
    assert_eq!(project.read(existing).unwrap().text, "New body");
    let images = project
      .read_attachments(existing, std::iter::once(asset.path.clone()), 3)
      .unwrap();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].bytes, asset.bytes);
    assert!(
      project
        .read_attachments(existing, std::iter::once(asset.path.clone()), 2)
        .unwrap()
        .is_empty()
    );
    assert!(project.git_status().unwrap().contains("离线草稿：2"));
    assert!(project.git_diff(existing).unwrap().contains("+New body"));
    assert!(project.git_diff(new).unwrap().contains("+Local post"));
    assert!(project.list().unwrap().iter().any(|doc| doc.path == new));
    project.restore_snapshot(new, "Local post").unwrap();
    project
      .write(existing, "Edited after restart", Some("New body"))
      .unwrap();
    fs::rename(offline, &fixture.remote).unwrap();
    let mut phases = Vec::new();
    let result = project
      .sync_document_with_progress(existing, &[], "Save article", true, |phase| {
        phases.push(phase)
      })
      .unwrap();
    assert_eq!(result.state, SyncState::Pushed);
    assert_eq!(
      phases,
      [
        SyncPhase::Fetching,
        SyncPhase::Committing,
        SyncPhase::Integrating,
        SyncPhase::Pushing
      ]
    );
    assert!(project.draft_source(existing).unwrap().is_none());
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/_posts/hello.md"])
        .unwrap()
        .stdout,
      b"Edited after restart"
    );
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/_assets/image.png"])
        .unwrap()
        .stdout,
      asset.bytes
    );
    assert_eq!(
      project
        .sync_document(new, &[], "Save new post", true)
        .unwrap()
        .state,
      SyncState::Pushed
    );
    assert_eq!(
      git(
        &fixture.remote,
        &["show", "main:source/updates/uncached.md"]
      )
      .unwrap()
      .stdout,
      b"Local post"
    );
    assert_eq!(
      fs::read_to_string(fixture.root.join("source").join(existing)).unwrap(),
      original
    );
    assert!(!fixture.root.join("source").join(new).exists());
  }

  #[test]
  fn a_different_cached_revision_cannot_replace_the_opened_document() {
    let fixture = fixture();
    let project = fixture.open();
    let path = Path::new("_posts/hello.md");
    let original = project.read(path).unwrap().text;
    fs::write(fixture.root.join("source").join(path), "User version").unwrap();
    assert!(matches!(
      project.write(path, "Stale edit", Some(&original)),
      Err(BackendError::Conflict(_))
    ));
    project
      .write(path, "Local draft", Some("User version"))
      .unwrap();
    assert_eq!(project.read(path).unwrap().text, "Local draft");
    let result = project
      .sync_document(path, &[], "Conflicting article", true)
      .unwrap();
    assert!(matches!(result.state, SyncState::Conflict(_)));
    assert_eq!(fixture.open().read(path).unwrap().text, "Local draft");
    assert_eq!(
      git(&fixture.remote, &["show", "main:source/_posts/hello.md"])
        .unwrap()
        .stdout,
      original.as_bytes()
    );
    assert_eq!(
      fs::read_to_string(fixture.root.join("source").join(path)).unwrap(),
      "User version"
    );
  }

  #[test]
  fn local_attachment_updates_are_atomic_and_stay_in_document_worktree() {
    let fixture = fixture();
    let project = fixture.open();
    let document = Path::new("_posts/hello.md");
    let attachment = PathBuf::from("_posts/_assets/hello/diagram.svg");
    project
      .write_attachments(
        document,
        &[Attachment {
          path: attachment.clone(),
          bytes: b"<svg>first</svg>".to_vec(),
        }],
      )
      .unwrap();
    project
      .write_attachments(
        document,
        &[Attachment {
          path: attachment.clone(),
          bytes: b"<svg>edited</svg>".to_vec(),
        }],
      )
      .unwrap();
    let worktree = project.ensure_worktree(document).unwrap();
    assert_eq!(
      fs::read(project.source_root_for(&worktree).unwrap().join(attachment)).unwrap(),
      b"<svg>edited</svg>"
    );
    assert!(
      !fixture
        .root
        .join("source/_posts/_assets/hello/diagram.svg")
        .exists()
    );
    assert!(
      project
        .write_attachments(
          document,
          &[Attachment {
            path: PathBuf::from("../outside.svg"),
            bytes: b"<svg />".to_vec(),
          }],
        )
        .is_err()
    );
  }

  #[test]
  fn explicit_sync_commits_document_and_attachment_then_pushes_primary() {
    let fixture = fixture();
    let project = fixture.open();
    let path = Path::new("_posts/hello.md");
    let before = project.read(path).unwrap();
    project
      .write(
        path,
        "---\ntitle: Updated\n---\nBody with image.\n",
        Some(&before.text),
      )
      .unwrap();
    let attachments = vec![Attachment {
      path: PathBuf::from("_posts/_assets/hello/chart.svg"),
      bytes: b"<svg />".to_vec(),
    }];
    let mut phases = Vec::new();
    let outcome = project
      .sync_document_with_progress(path, &attachments, "Update article", true, |phase| {
        phases.push(phase);
      })
      .unwrap();
    assert_eq!(outcome.state, SyncState::Pushed);
    assert_eq!(
      phases,
      [
        SyncPhase::Committing,
        SyncPhase::Fetching,
        SyncPhase::Integrating,
        SyncPhase::Pushing,
      ]
    );
    let remote_copy = fixture._temp.path().join("remote-copy");
    Command::new("git")
      .args(["clone", "-q"])
      .arg(&fixture.remote)
      .arg(&remote_copy)
      .status()
      .unwrap();
    assert!(
      fs::read_to_string(remote_copy.join("source/_posts/hello.md"))
        .unwrap()
        .contains("Body with image")
    );
    assert_eq!(
      fs::read(remote_copy.join("source/_posts/_assets/hello/chart.svg")).unwrap(),
      b"<svg />"
    );
    let history = git(&remote_copy, &["log", "--format=%s", "-n", "3"]).unwrap();
    let history = String::from_utf8_lossy(&history.stdout);
    assert!(history.contains("Merge Ngwriter document branch"));
  }

  #[test]
  fn one_explicit_sync_integrates_two_isolated_document_branches() {
    let fixture = fixture();
    let project = fixture.open();
    let first_path = Path::new("_posts/hello.md");
    let second_path = Path::new("updates/index.md");
    let first_before = project.read(first_path).unwrap();
    let second_before = project.read(second_path).unwrap();

    project
      .write(
        first_path,
        "---\ntitle: Updated article\n---\nArticle from branch one.\n",
        Some(&first_before.text),
      )
      .unwrap();
    project
      .write(
        second_path,
        "---\nlayout: updates\ntitle: Updates\n---\nUpdate from branch two.\n",
        Some(&second_before.text),
      )
      .unwrap();

    let first_branch = project.document_branch(first_path);
    let second_branch = project.document_branch(second_path);
    assert_ne!(first_branch, second_branch);
    let first_worktree = project.ensure_worktree(first_path).unwrap();
    let second_worktree = project.ensure_worktree(second_path).unwrap();
    assert_ne!(first_worktree, second_worktree);

    let first_commit = project
      .sync_document(first_path, &[], "Edit article locally", false)
      .unwrap()
      .commit
      .unwrap();
    let second_commit = project
      .sync_document(second_path, &[], "Edit update locally", false)
      .unwrap()
      .commit
      .unwrap();
    assert_ne!(first_commit, second_commit);

    let first_files = git(
      &first_worktree,
      &["show", "--format=", "--name-only", &first_commit],
    )
    .unwrap();
    let second_files = git(
      &second_worktree,
      &["show", "--format=", "--name-only", &second_commit],
    )
    .unwrap();
    assert_eq!(
      String::from_utf8_lossy(&first_files.stdout).trim(),
      "source/_posts/hello.md"
    );
    assert_eq!(
      String::from_utf8_lossy(&second_files.stdout).trim(),
      "source/updates/index.md"
    );

    let outcome = project
      .sync_document(first_path, &[], "Integrate pending documents", true)
      .unwrap();
    assert_eq!(outcome.state, SyncState::Pushed);

    let remote_copy = fixture._temp.path().join("remote-two-documents");
    Command::new("git")
      .args(["clone", "-q"])
      .arg(&fixture.remote)
      .arg(&remote_copy)
      .status()
      .unwrap();
    assert!(
      fs::read_to_string(remote_copy.join("source/_posts/hello.md"))
        .unwrap()
        .contains("Article from branch one")
    );
    assert!(
      fs::read_to_string(remote_copy.join("source/updates/index.md"))
        .unwrap()
        .contains("Update from branch two")
    );
    let history = git(&remote_copy, &["log", "--format=%s", "-n", "5"]).unwrap();
    let history = String::from_utf8_lossy(&history.stdout);
    assert!(history.contains(&first_branch));
    assert!(history.contains(&second_branch));
  }

  #[test]
  fn failed_push_keeps_commit_and_retry_is_idempotent() {
    let fixture = fixture();
    let project = fixture.open();
    let path = Path::new("_posts/hello.md");
    let before = project.read(path).unwrap();
    project
      .write(
        path,
        "---\ntitle: Updated\n---\nRetry me\n",
        Some(&before.text),
      )
      .unwrap();
    let hook = fixture.remote.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();
    let pending = project
      .sync_document(path, &[], "Retry article", true)
      .unwrap();
    assert!(matches!(pending.state, SyncState::PendingPush(_)));
    let integration = project
      .ensure_integration_worktree(
        &project.integration_remote_ref(),
        &project.read_moves().unwrap(),
      )
      .unwrap();
    let first_integration =
      String::from_utf8_lossy(&git(&integration, &["rev-parse", "HEAD"]).unwrap().stdout)
        .trim()
        .to_string();
    let root_head =
      String::from_utf8_lossy(&git(&fixture.root, &["rev-parse", "HEAD"]).unwrap().stdout)
        .trim()
        .to_string();
    fs::remove_file(hook).unwrap();
    let pushed = project
      .sync_document(path, &[], "Retry article", true)
      .unwrap();
    assert_eq!(pushed.state, SyncState::Pushed);
    let pushed_remote = String::from_utf8_lossy(
      &Command::new("git")
        .arg("--git-dir")
        .arg(&fixture.remote)
        .args(["rev-parse", "refs/heads/main"])
        .output()
        .unwrap()
        .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(pushed_remote, first_integration);
    let retried = project
      .sync_document(path, &[], "Retry article", true)
      .unwrap();
    assert_eq!(retried.state, SyncState::Pushed);
    let second_remote = String::from_utf8_lossy(
      &Command::new("git")
        .arg("--git-dir")
        .arg(&fixture.remote)
        .args(["rev-parse", "refs/heads/main"])
        .output()
        .unwrap()
        .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(pushed_remote, second_remote);
    let second_root =
      String::from_utf8_lossy(&git(&fixture.root, &["rev-parse", "HEAD"]).unwrap().stdout)
        .trim()
        .to_string();
    assert_eq!(root_head, second_root);
  }

  #[test]
  fn sync_works_with_arbitrary_dirty_user_worktree_without_changing_it() {
    let fixture = fixture();
    git_at(&fixture.root, &["switch", "-c", "user-work"]);
    let user_file = fixture.root.join("source/updates/index.md");
    fs::write(&user_file, "---\nlayout: updates\ntitle: User edit\n---\n").unwrap();
    fs::write(fixture.root.join("user-scratch.txt"), "keep me\n").unwrap();
    let user_contents = fs::read(&user_file).unwrap();
    let user_status = git(&fixture.root, &["status", "--porcelain"])
      .unwrap()
      .stdout;
    let user_branch = git(&fixture.root, &["branch", "--show-current"])
      .unwrap()
      .stdout;
    let user_head = git(&fixture.root, &["rev-parse", "HEAD"]).unwrap().stdout;

    let project = fixture.open();
    let path = Path::new("_posts/hello.md");
    let before = project.read(path).unwrap();
    project
      .write(
        path,
        "---\ntitle: Updated\n---\nSaved while the project checkout is dirty.\n",
        Some(&before.text),
      )
      .unwrap();
    let outcome = project
      .sync_document(path, &[], "Save while user worktree is dirty", true)
      .unwrap();
    assert_eq!(outcome.state, SyncState::Pushed);

    assert_eq!(
      git(&fixture.root, &["branch", "--show-current"])
        .unwrap()
        .stdout,
      user_branch
    );
    assert_eq!(
      git(&fixture.root, &["rev-parse", "HEAD"]).unwrap().stdout,
      user_head
    );
    assert_eq!(
      git(&fixture.root, &["status", "--porcelain"])
        .unwrap()
        .stdout,
      user_status
    );
    assert_eq!(fs::read(user_file).unwrap(), user_contents);
    assert_eq!(
      fs::read_to_string(fixture.root.join("user-scratch.txt")).unwrap(),
      "keep me\n"
    );

    let remote_copy = fixture._temp.path().join("remote-dirty-checkout");
    Command::new("git")
      .args(["clone", "-q"])
      .arg(&fixture.remote)
      .arg(&remote_copy)
      .status()
      .unwrap();
    assert!(
      fs::read_to_string(remote_copy.join("source/_posts/hello.md"))
        .unwrap()
        .contains("Saved while the project checkout is dirty")
    );
    assert_eq!(
      fs::read_to_string(remote_copy.join("source/updates/index.md")).unwrap(),
      "---\nlayout: updates\ntitle: Updates\n---\n"
    );
  }

  #[test]
  fn document_branch_uses_confirmed_remote_head_without_local_primary_commits() {
    let fixture = fixture();
    // Simulate an unpublished commit in the user's checkout. It must not be
    // copied into an Ngwriter document branch or included in its commit.
    fs::write(fixture.root.join("local-only.txt"), "keep local\n").unwrap();
    git_at(&fixture.root, &["add", "local-only.txt"]);
    git_at(
      &fixture.root,
      &["commit", "-qm", "unpublished local change"],
    );
    let local_head =
      String::from_utf8_lossy(&git(&fixture.root, &["rev-parse", "HEAD"]).unwrap().stdout)
        .trim()
        .to_string();

    let project = fixture.open();
    let path = Path::new("_posts/hello.md");
    let before = project.read(path).unwrap();
    project
      .write(
        path,
        "---\ntitle: Remote baseline\n---\nDocument only\n",
        Some(&before.text),
      )
      .unwrap();
    let outcome = project
      .sync_document(path, &[], "Remote baseline document", false)
      .unwrap();
    let commit = outcome.commit.unwrap();
    let files = git(
      &project.ensure_worktree(path).unwrap(),
      &["show", "--format=", "--name-only", &commit],
    )
    .unwrap();
    assert_eq!(
      String::from_utf8_lossy(&files.stdout).trim(),
      "source/_posts/hello.md"
    );
    let branch = project.document_branch(path);
    assert!(
      !project
        .is_ancestor(&fixture.root, &local_head, &branch)
        .unwrap()
    );
  }

  #[test]
  fn attaching_a_remote_cannot_publish_a_local_only_projects_unrelated_history() {
    let fixture = fixture();
    git_at(&fixture.root, &["remote", "remove", "origin"]);
    fs::write(fixture.root.join("local-only.txt"), "private change").unwrap();
    git_at(&fixture.root, &["add", "local-only.txt"]);
    git_at(&fixture.root, &["commit", "-qm", "private commit"]);
    let project = fixture.open();
    let path = Path::new("updates/local.md");
    project.write(path, "New entry", None).unwrap();
    git_at(
      &fixture.root,
      &["remote", "add", "origin", fixture.remote.to_str().unwrap()],
    );
    let result = project
      .sync_document(path, &[], "Save article", true)
      .unwrap();
    assert!(matches!(result.state, SyncState::Conflict(_)));
    assert!(
      !command(&fixture.remote, &["show", "main:local-only.txt"])
        .unwrap()
        .status
        .success()
    );
    assert_eq!(project.read(path).unwrap().text, "New entry");
  }

  #[test]
  fn document_state_isolated_for_each_remote_primary_target() {
    let fixture = fixture();
    let origin_main = fixture.open();
    let origin_other =
      NgwgProject::open(&fixture.root, &fixture.worktrees, "origin", "release").unwrap();
    let path = Path::new("_posts/hello.md");
    assert_ne!(
      origin_main.document_branch(path),
      origin_other.document_branch(path)
    );
    assert_ne!(
      origin_main.worktree_path(path),
      origin_other.worktree_path(path)
    );
    assert_ne!(origin_main.registry_root, origin_other.registry_root);
    assert_ne!(
      origin_main.integration_remote_ref(),
      origin_other.integration_remote_ref()
    );
  }

  #[test]
  fn merge_conflict_aborts_primary_merge_and_preserves_document_branch() {
    let fixture = fixture();
    let project = fixture.open();
    let path = Path::new("_posts/hello.md");
    let before = project.read(path).unwrap();
    project
      .write(
        path,
        "---\ntitle: Ngwriter\n---\nLocal side\n",
        Some(&before.text),
      )
      .unwrap();
    let remote_peer = fixture._temp.path().join("peer");
    Command::new("git")
      .args(["clone", "-q"])
      .arg(&fixture.remote)
      .arg(&remote_peer)
      .status()
      .unwrap();
    git_at(&remote_peer, &["config", "user.name", "Remote Test"]);
    git_at(
      &remote_peer,
      &["config", "user.email", "remote@example.test"],
    );
    fs::write(
      remote_peer.join("source/_posts/hello.md"),
      "---\ntitle: Remote\n---\nRemote side\n",
    )
    .unwrap();
    git_at(&remote_peer, &["add", "source/_posts/hello.md"]);
    git_at(&remote_peer, &["commit", "-qm", "remote edit"]);
    git_at(&remote_peer, &["push", "origin", "main"]);
    let outcome = project
      .sync_document(path, &[], "Local edit", true)
      .unwrap();
    assert!(matches!(outcome.state, SyncState::Conflict(_)));
    assert!(project.read(path).unwrap().text.contains("Local side"));
    let status = git(&fixture.root, &["status", "--porcelain"]).unwrap();
    assert!(
      status.stdout.is_empty(),
      "primary tree should be clean after abort"
    );
  }
}
