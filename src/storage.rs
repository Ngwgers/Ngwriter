use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeSet, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, StorageError>;

#[derive(Debug)]
pub enum StorageError {
  Io(std::io::Error),
  Database(rusqlite::Error),
  InvalidPath(String),
  Conflict(PathBuf),
}

impl fmt::Display for StorageError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Io(error) => write!(f, "{error}"),
      Self::Database(error) => write!(f, "{error}"),
      Self::InvalidPath(error) => write!(f, "{error}"),
      Self::Conflict(path) => write!(f, "File changed outside Ngwriter: {}", path.display()),
    }
  }
}

impl Error for StorageError {}

impl From<std::io::Error> for StorageError {
  fn from(error: std::io::Error) -> Self {
    Self::Io(error)
  }
}

impl From<rusqlite::Error> for StorageError {
  fn from(error: rusqlite::Error) -> Self {
    Self::Database(error)
  }
}

#[derive(Clone, Debug)]
pub struct Entry {
  pub path: PathBuf,
  pub title: String,
  pub modified: SystemTime,
}

#[derive(Clone, Debug)]
pub struct Document {
  pub path: PathBuf,
  pub text: String,
}

#[derive(Clone, Debug)]
pub struct Recovery {
  pub path: PathBuf,
  pub text: String,
  pub baseline: Option<String>,
  pub updated: i64,
  /// A complete snapshot has all files that belonged to the save request.
  /// Pending snapshots are deliberately retained after a restart because the
  /// document body alone is not enough to prove that its attachments landed.
  pub snapshot_complete: bool,
}

#[derive(Clone, Debug)]
pub struct TrashEntry {
  pub id: String,
  pub path: PathBuf,
  pub deleted: i64,
  pub title: String,
  pub converted_to: Option<PathBuf>,
}

/// A source-directory store. All document paths are relative to `root`.
/// Recovery and trash live in an explicitly supplied application state directory.
pub struct Store {
  root: PathBuf,
  state_dir: PathBuf,
  database: Connection,
  workspace: String,
  trash_workspace: String,
}

impl Store {
  pub fn open(root: &Path, state_dir: &Path) -> Result<Self> {
    Self::open_for_workspace(root, state_dir, root)
  }

  /// Open a source store while keeping recovery and trash records isolated to
  /// the owning workspace. `root` is the local notes directory; `workspace`
  /// identifies the editor project that owns the records.
  pub fn open_for_workspace(root: &Path, state_dir: &Path, workspace: &Path) -> Result<Self> {
    fs::create_dir_all(root)?;
    fs::create_dir_all(state_dir)?;
    let root = root.canonicalize()?;
    let state_dir = state_dir.canonicalize()?;
    if state_dir.starts_with(&root) {
      return Err(StorageError::InvalidPath(
        "Application state must be outside the source directory".into(),
      ));
    }
    let database = Connection::open(state_dir.join("recovery.sqlite3"))?;
    database.busy_timeout(std::time::Duration::from_secs(3))?;
    database.execute_batch(
      "PRAGMA journal_mode=WAL;
       PRAGMA synchronous=FULL;
       CREATE TABLE IF NOT EXISTS recovery (
         workspace TEXT NOT NULL,
         path TEXT NOT NULL,
         text TEXT NOT NULL,
         baseline TEXT,
         updated INTEGER NOT NULL,
         snapshot_complete INTEGER NOT NULL DEFAULT 1,
         PRIMARY KEY(workspace, path)
       );
       CREATE TABLE IF NOT EXISTS trash (
         id TEXT PRIMARY KEY,
         workspace TEXT NOT NULL,
         path TEXT NOT NULL,
         deleted INTEGER NOT NULL
       );
       CREATE INDEX IF NOT EXISTS trash_lookup ON trash (workspace, path);",
    )?;
    // Databases created by older Ngwriter versions do not have the snapshot
    // marker. Existing rows describe the old text-only checkpoint protocol,
    // so treating them as complete preserves their recovery behaviour.
    let has_snapshot_column: bool = database
      .prepare("PRAGMA table_info(recovery)")?
      .query_map([], |row| row.get::<_, String>(1))?
      .collect::<std::result::Result<Vec<_>, _>>()?
      .into_iter()
      .any(|name| name == "snapshot_complete");
    if !has_snapshot_column {
      database.execute(
        "ALTER TABLE recovery ADD COLUMN snapshot_complete INTEGER NOT NULL DEFAULT 1",
        [],
      )?;
    }
    // Only the currently hidden version owns a path. Archived snapshots are
    // independent versions, including after the original path is reused.
    let transaction = database.unchecked_transaction()?;
    let migrated: bool = transaction.query_row(
      "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='hidden_documents')",
      [],
      |row| row.get(0),
    )?;
    if !migrated {
      transaction.execute_batch(
        "ALTER TABLE trash ADD COLUMN title TEXT;
         ALTER TABLE trash ADD COLUMN converted_to TEXT;
         ALTER TABLE trash ADD COLUMN pending TEXT;
         CREATE TABLE hidden_documents (
           workspace TEXT NOT NULL,
           path TEXT NOT NULL,
           id TEXT NOT NULL,
           fingerprint TEXT,
           PRIMARY KEY (workspace, path)
         );
         INSERT OR REPLACE INTO hidden_documents (workspace, path, id)
         SELECT workspace, path, id FROM trash
         WHERE instr(CAST(workspace AS BLOB), x'00') > 0 ORDER BY deleted, rowid;",
      )?;
    }
    transaction.commit()?;
    // Keep the legacy notes workspace key stable so existing standalone-note
    // recovery rows remain visible after upgrading. Project sessions pass the
    // project root here, giving each project a distinct key in the same DB.
    let workspace = path_key(&workspace.canonicalize()?)?;
    Ok(Self {
      root,
      state_dir,
      database,
      trash_workspace: workspace.clone(),
      workspace,
    })
  }

  /// A project may publish the same path to several independent Git targets.
  /// Keep the recovery key stable while scoping local trash to just one target.
  pub fn with_project_trash(mut self, remote: &str, branch: &str) -> Self {
    self.trash_workspace = format!("{}\0{remote}\0{branch}", self.workspace);
    self
  }

  pub fn root(&self) -> &Path {
    &self.root
  }

  pub fn list(&self) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    self.scan(&self.root, &mut entries)?;
    entries.sort_by(|a, b| {
      b.modified
        .cmp(&a.modified)
        .then_with(|| a.path.cmp(&b.path))
    });
    Ok(entries)
  }

  pub fn read(&self, path: &Path) -> Result<Document> {
    let full_path = self.resolve(path, false)?;
    Ok(Document {
      path: path.to_path_buf(),
      text: fs::read_to_string(full_path)?,
    })
  }

  /// `None` means create-only. `Some` must exactly match the bytes last read.
  /// The original document is retained if the comparison or write fails.
  pub fn save(&self, path: &Path, text: &str, expected: Option<&str>) -> Result<()> {
    let full_path = self.resolve(path, true)?;
    self.compare(&full_path, path, expected)?;
    let parent = full_path
      .parent()
      .ok_or_else(|| StorageError::InvalidPath("A document needs a parent directory".into()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    if expected.is_some() {
      temporary
        .as_file()
        .set_permissions(fs::metadata(&full_path)?.permissions())?;
    }
    temporary.write_all(text.as_bytes())?;
    temporary.as_file().sync_all()?;
    self.compare(&full_path, path, expected)?;
    if expected.is_some() {
      temporary
        .persist(&full_path)
        .map_err(|error| StorageError::Io(error.error))?;
    } else {
      temporary.persist_noclobber(&full_path).map_err(|error| {
        if error.error.kind() == std::io::ErrorKind::AlreadyExists {
          StorageError::Conflict(path.into())
        } else {
          StorageError::Io(error.error)
        }
      })?;
    }
    File::open(parent)?.sync_all()?;
    Ok(())
  }

  pub fn create(&self, text: &str) -> Result<Document> {
    let path = PathBuf::from(format!("note-{}.md", unique_id()));
    self.save(&path, text, None)?;
    Ok(Document {
      path,
      text: text.into(),
    })
  }

  pub fn checkpoint(&self, path: &Path, text: &str, baseline: Option<&str>) -> Result<()> {
    self.write_checkpoint(path, text, baseline, true)
  }

  /// Record a save whose attachments still need to be written. Such a record
  /// must survive a crash even if the document body was already persisted.
  pub fn checkpoint_pending(&self, path: &Path, text: &str, baseline: Option<&str>) -> Result<()> {
    self.write_checkpoint(path, text, baseline, false)
  }

  fn write_checkpoint(
    &self,
    path: &Path,
    text: &str,
    baseline: Option<&str>,
    snapshot_complete: bool,
  ) -> Result<()> {
    validate_document_path(path)?;
    self.database.execute(
      "INSERT INTO recovery (workspace, path, text, baseline, updated, snapshot_complete)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6)
       ON CONFLICT(workspace, path) DO UPDATE SET
         text=excluded.text, baseline=excluded.baseline, updated=excluded.updated,
         snapshot_complete=excluded.snapshot_complete",
      params![
        self.workspace,
        path_key(path)?,
        text,
        baseline,
        timestamp(),
        i64::from(snapshot_complete)
      ],
    )?;
    Ok(())
  }

  pub fn clear_checkpoint(&self, path: &Path) -> Result<()> {
    self.database.execute(
      "DELETE FROM recovery WHERE workspace=?1 AND path=?2",
      params![self.workspace, path_key(path)?],
    )?;
    Ok(())
  }

  /// Mark a pending document-plus-attachment checkpoint complete before its
  /// row is removed. This ordering makes a crash after the files are durable
  /// recoverable by the next catalog scan.
  pub fn complete_checkpoint(&self, path: &Path) -> Result<()> {
    self.database.execute(
      "UPDATE recovery SET snapshot_complete=1 WHERE workspace=?1 AND path=?2",
      params![self.workspace, path_key(path)?],
    )?;
    Ok(())
  }

  pub fn recoveries(&self) -> Result<Vec<Recovery>> {
    let mut statement = self.database.prepare(
      "SELECT path, text, baseline, updated, snapshot_complete
       FROM recovery WHERE workspace=?1 ORDER BY updated DESC",
    )?;
    let rows = statement.query_map([&self.workspace], |row| {
      Ok(Recovery {
        path: PathBuf::from(row.get::<_, String>(0)?),
        text: row.get(1)?,
        baseline: row.get(2)?,
        updated: row.get(3)?,
        snapshot_complete: row.get::<_, i64>(4)? != 0,
      })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
  }

  pub fn trash(&self, path: &Path, expected: &str) -> Result<()> {
    let source = self.resolve(path, false)?;
    self.compare(&source, path, Some(expected))?;
    self.archive(
      path,
      expected,
      Some(fs::metadata(&source)?.permissions()),
      None,
      None,
    )?;
    // Recheck after the durable copy. A conflict keeps both versions available.
    self.compare(&source, path, Some(expected))?;
    fs::remove_file(&source)?;
    File::open(source.parent().unwrap())?.sync_all()?;
    self.clear_checkpoint(path)?;
    Ok(())
  }

  /// Project trash is a local snapshot and a membership record. Retain the
  /// source file and its assets, including unpublished worktree changes.
  pub fn archive_project_document(
    &self,
    document: &Document,
    converted_to: Option<(&Path, Option<&str>)>,
    pending: &BTreeSet<PathBuf>,
  ) -> Result<()> {
    let path = document.path.components().collect::<PathBuf>();
    self.archive(&path, &document.text, None, converted_to, Some(pending))
  }

  fn archive(
    &self,
    path: &Path,
    expected: &str,
    permissions: Option<fs::Permissions>,
    converted_to: Option<(&Path, Option<&str>)>,
    pending: Option<&BTreeSet<PathBuf>>,
  ) -> Result<()> {
    validate_document_path(path)?;
    let id = unique_id();
    let trash_dir = self.state_dir.join("trash");
    fs::create_dir_all(&trash_dir)?;
    if trash_dir.canonicalize()? != trash_dir {
      return Err(StorageError::InvalidPath("回收站路径无效".into()));
    }
    let target = trash_dir.join(format!("{id}.md"));
    let mut copy = tempfile::NamedTempFile::new_in(&trash_dir)?;
    if let Some(permissions) = permissions {
      copy.as_file().set_permissions(permissions)?;
    }
    copy.write_all(expected.as_bytes())?;
    copy.as_file().sync_all()?;
    let transaction = self.database.unchecked_transaction()?;
    let key = path_key(path)?;
    let assets = pending
      .map(serde_yaml::to_string)
      .transpose()
      .map_err(|error| StorageError::InvalidPath(error.to_string()))?;
    transaction.execute(
      "INSERT INTO trash (id, workspace, path, deleted, title, converted_to, pending)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
      params![
        id,
        self.trash_workspace,
        key,
        timestamp(),
        title(expected, path),
        converted_to
          .map(|(target, _)| path_key(target))
          .transpose()?,
        assets
      ],
    )?;
    if pending.is_some() {
      transaction.execute(
        "INSERT INTO hidden_documents (workspace, path, id, fingerprint) VALUES (?1, ?2, ?3, ?4)",
        params![self.trash_workspace, key, id, fingerprint(expected)?],
      )?;
    }
    if let Some((destination, replaced_id)) = converted_to {
      self.activate_created(destination, replaced_id)?;
    }
    copy
      .persist_noclobber(&target)
      .map_err(|error| StorageError::Io(error.error))?;
    if let Err(error) = File::open(&trash_dir).and_then(|dir| dir.sync_all()) {
      let _ = fs::remove_file(target);
      return Err(error.into());
    }
    if let Err(error) = transaction.commit() {
      let _ = fs::remove_file(target);
      return Err(error.into());
    }
    Ok(())
  }

  pub fn finish_create(&self, path: &Path, replaced_id: Option<&str>) -> Result<()> {
    let transaction = self.database.unchecked_transaction()?;
    self.activate_created(path, replaced_id)?;
    transaction.commit()?;
    Ok(())
  }

  fn activate_created(&self, path: &Path, replaced_id: Option<&str>) -> Result<()> {
    if let Some(id) = replaced_id {
      self.unhide(path, id)?;
    } else if self.is_trashed(path)? {
      return Err(StorageError::Conflict(path.into()));
    }
    self.clear_checkpoint(path)
  }

  pub fn is_trashed(&self, path: &Path) -> Result<bool> {
    self
      .database
      .query_row(
        "SELECT EXISTS(SELECT 1 FROM hidden_documents WHERE workspace=?1 AND path=?2)",
        params![
          self.trash_workspace,
          path_key(&path.components().collect::<PathBuf>())?
        ],
        |row| row.get(0),
      )
      .map_err(Into::into)
  }

  pub fn has_archived_versions(&self, path: &Path) -> Result<bool> {
    Ok(self.database.query_row(
      "SELECT EXISTS(SELECT 1 FROM trash WHERE workspace=?1 AND path=?2)",
      params![
        self.trash_workspace,
        path_key(&path.components().collect::<PathBuf>())?
      ],
      |row| row.get(0),
    )?)
  }

  pub fn hidden_paths(&self) -> Result<HashSet<PathBuf>> {
    let mut statement = self
      .database
      .prepare("SELECT path FROM hidden_documents WHERE workspace=?1")?;
    let rows = statement.query_map([&self.trash_workspace], |row| {
      Ok(PathBuf::from(row.get::<_, String>(0)?))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
  }

  pub fn hidden_id(&self, path: &Path) -> Result<Option<String>> {
    Ok(
      self
        .database
        .query_row(
          "SELECT id FROM hidden_documents WHERE workspace=?1 AND path=?2",
          params![
            self.trash_workspace,
            path_key(&path.components().collect::<PathBuf>())?
          ],
          |row| row.get(0),
        )
        .optional()?,
    )
  }

  /// The private project copy can outlive the local trash snapshot. Never
  /// replace an external edit just because its path is currently hidden.
  pub fn verify_hidden(&self, path: &Path, id: &str, current: &str) -> Result<()> {
    let digest: Option<String> = self.database.query_row(
      "SELECT fingerprint FROM hidden_documents WHERE workspace=?1 AND path=?2 AND id=?3",
      params![
        self.trash_workspace,
        path_key(&path.components().collect::<PathBuf>())?,
        id
      ],
      |row| row.get(0),
    )?;
    let same = match digest {
      Some(digest) => fingerprint(current)? == digest,
      None => self.trashed_document(id)?.text == current,
    };
    if !same {
      return Err(StorageError::Conflict(path.into()));
    }
    Ok(())
  }

  fn unhide(&self, path: &Path, id: &str) -> Result<()> {
    let count = self.database.execute(
      "DELETE FROM hidden_documents WHERE workspace=?1 AND path=?2 AND id=?3",
      params![
        self.trash_workspace,
        path_key(&path.components().collect::<PathBuf>())?,
        id
      ],
    )?;
    if count == 0 {
      return Err(StorageError::Conflict(path.into()));
    }
    Ok(())
  }

  pub fn trash_entries(&self) -> Result<Vec<TrashEntry>> {
    let mut statement = self
      .database
      .prepare("SELECT id, path, deleted, title, converted_to FROM trash WHERE workspace=?1 ORDER BY deleted DESC, rowid DESC")?;
    let rows = statement.query_map([&self.trash_workspace], |row| {
      Ok(TrashEntry {
        id: row.get(0)?,
        path: PathBuf::from(row.get::<_, String>(1)?),
        deleted: row.get(2)?,
        title: row
          .get::<_, Option<String>>(3)?
          .unwrap_or_else(|| "已回收文档".into()),
        converted_to: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
      })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
  }

  /// Restore without overwriting an existing source file.
  pub fn restore(&self, id: &str) -> Result<Document> {
    let mut document = self.trashed_document(id)?;
    if self.resolve(&document.path, true)?.try_exists()? {
      document.path = restored_path(&document.path, |candidate| {
        Ok(self.resolve(candidate, true)?.try_exists()?)
      })?;
    }
    self.save(&document.path, &document.text, None)?;
    self.finish_restore(id)?;
    Ok(document)
  }

  pub fn trashed_document(&self, id: &str) -> Result<Document> {
    let path: String = self.database.query_row(
      "SELECT path FROM trash WHERE id=?1 AND workspace=?2",
      params![id, self.trash_workspace],
      |row| row.get(0),
    )?;
    let text = fs::read_to_string(self.snapshot_path(id)?)?;
    validate_document_path(Path::new(&path))?;
    Ok(Document {
      path: path.into(),
      text,
    })
  }

  pub fn finish_restore(&self, id: &str) -> Result<()> {
    self.remove_snapshot(id, true)
  }

  pub fn purge(&self, id: &str) -> Result<()> {
    self.remove_snapshot(id, false)
  }

  pub fn trash_assets(&self, id: &str) -> Result<Option<BTreeSet<PathBuf>>> {
    let encoded: Option<String> = self.database.query_row(
      "SELECT pending FROM trash WHERE id=?1 AND workspace=?2",
      params![id, self.trash_workspace],
      |row| row.get(0),
    )?;
    encoded
      .map(|yaml| serde_yaml::from_str(&yaml))
      .transpose()
      .map_err(|error| StorageError::InvalidPath(error.to_string()))
  }

  fn snapshot_path(&self, id: &str) -> Result<PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
      return Err(StorageError::InvalidPath("Invalid trash identifier".into()));
    }
    let file = self.state_dir.join("trash").join(format!("{id}.md"));
    if file.canonicalize()? != file || !file.is_file() {
      return Err(StorageError::InvalidPath("回收文件路径无效".into()));
    }
    Ok(file)
  }

  fn remove_snapshot(&self, id: &str, restore: bool) -> Result<()> {
    let transaction = self.database.unchecked_transaction()?;
    let removed = transaction.execute(
      "DELETE FROM trash WHERE id=?1 AND workspace=?2",
      params![id, self.trash_workspace],
    )?;
    if removed == 0 {
      return Err(StorageError::InvalidPath(
        "回收记录已处理，请刷新列表".into(),
      ));
    }
    let file = self.snapshot_path(id)?;
    if restore {
      transaction.execute(
        "DELETE FROM hidden_documents WHERE workspace=?1 AND id=?2",
        params![self.trash_workspace, id],
      )?;
    } else {
      // Legacy snapshots have no fingerprint. Preserve only a comparison
      // token, never the deleted text, after permanently removing a version.
      transaction.execute(
        "UPDATE hidden_documents SET fingerprint=?3
         WHERE workspace=?1 AND id=?2 AND fingerprint IS NULL",
        params![
          self.trash_workspace,
          id,
          fingerprint(&fs::read_to_string(&file)?)?
        ],
      )?;
    }
    let directory = file.parent().unwrap();
    let staged = directory.join(format!("{id}.removing-{}", unique_id()));
    fs::rename(&file, &staged)?;
    if let Err(error) = transaction.commit() {
      fs::rename(&staged, &file)?;
      return Err(error.into());
    }
    fs::remove_file(staged)?;
    File::open(directory)?.sync_all()?;
    Ok(())
  }

  fn compare(&self, full_path: &Path, relative: &Path, expected: Option<&str>) -> Result<()> {
    match (fs::read_to_string(full_path), expected) {
      (Ok(current), Some(old)) if current == old => Ok(()),
      (Err(error), None) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
      (Err(error), _) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
      _ => Err(StorageError::Conflict(relative.into())),
    }
  }

  fn resolve(&self, relative: &Path, allow_missing: bool) -> Result<PathBuf> {
    validate_document_path(relative)?;
    let mut full_path = self.root.clone();
    for part in relative.components() {
      full_path.push(part.as_os_str());
      match fs::symlink_metadata(&full_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
          return Err(StorageError::InvalidPath(format!(
            "Symbolic links cannot be edited: {}",
            relative.display()
          )));
        }
        Ok(_) => {}
        Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => {
          if full_path != self.root.join(relative) {
            return Err(StorageError::InvalidPath(format!(
              "The parent directory does not exist: {}",
              relative.display()
            )));
          }
        }
        Err(error) => return Err(error.into()),
      }
    }
    Ok(full_path)
  }

  fn scan(&self, directory: &Path, entries: &mut Vec<Entry>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
      let entry = entry?;
      let file_type = entry.file_type()?;
      if file_type.is_symlink() || entry.file_name().to_string_lossy().starts_with('.') {
        continue;
      }
      if file_type.is_dir() {
        self.scan(&entry.path(), entries)?;
      } else if file_type.is_file() && is_markdown(&entry.path()) {
        let text = fs::read_to_string(entry.path())?;
        entries.push(Entry {
          path: entry.path().strip_prefix(&self.root).unwrap().into(),
          title: title(&text, &entry.path()),
          modified: entry.metadata()?.modified().unwrap_or(UNIX_EPOCH),
        });
      }
    }
    Ok(())
  }
}

fn fingerprint(text: &str) -> Result<String> {
  gtk::glib::compute_checksum_for_data(gtk::glib::ChecksumType::Sha256, text.as_bytes())
    .map(|value| value.to_string())
    .ok_or_else(|| StorageError::InvalidPath("无法验证回收版本".into()))
}

pub fn restored_path(
  path: &Path,
  mut occupied: impl FnMut(&Path) -> Result<bool>,
) -> Result<PathBuf> {
  validate_document_path(path)?;
  let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("note");
  let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("md");
  for index in 1..=1000 {
    let suffix = if index == 1 {
      String::new()
    } else {
      format!("-{index}")
    };
    let candidate = path.with_file_name(format!("{stem}-restored{suffix}.{extension}"));
    if !occupied(&candidate)? {
      return Ok(candidate);
    }
  }
  Err(StorageError::InvalidPath("没有可用的恢复文件名".into()))
}

fn validate_document_path(path: &Path) -> Result<()> {
  if path.as_os_str().is_empty()
    || path
      .components()
      .any(|part| !matches!(part, Component::Normal(_)))
    || !is_markdown(path)
  {
    return Err(StorageError::InvalidPath(format!(
      "Expected a relative Markdown path: {}",
      path.display()
    )));
  }
  Ok(())
}

pub fn title(text: &str, path: &Path) -> String {
  let body = if let Some(tail) = text
    .strip_prefix("---\n")
    .or_else(|| text.strip_prefix("---\r\n"))
  {
    if let Some(end) = tail.lines().position(|line| line == "---") {
      let header = tail.lines().take(end).collect::<Vec<_>>().join("\n");
      if let Ok(meta) = serde_yaml::from_str::<serde_yaml::Value>(&header) {
        if let Some(value) = meta.get("title").and_then(|value| value.as_str()) {
          if !value.trim().is_empty() {
            return value.trim().into();
          }
        }
      }
      tail.lines().skip(end + 1).collect::<Vec<_>>().join("\n")
    } else {
      text.into()
    }
  } else {
    text.into()
  };
  body
    .lines()
    .map(|line| line.trim().trim_start_matches('#').trim())
    .find(|line| !line.is_empty() && !line.starts_with("<!--"))
    .map(|line| line.chars().take(80).collect())
    .unwrap_or_else(|| {
      path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into()
    })
}

pub fn new_path() -> PathBuf {
  PathBuf::from(format!("note-{}.md", unique_id()))
}

fn is_markdown(path: &Path) -> bool {
  path
    .extension()
    .and_then(|ext| ext.to_str())
    .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

fn path_key(path: &Path) -> Result<String> {
  path
    .to_str()
    .map(String::from)
    .ok_or_else(|| StorageError::InvalidPath("This path cannot be represented as UTF-8".into()))
}

fn timestamp() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs() as i64
}

fn unique_id() -> String {
  format!(
    "{}-{}",
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap_or_default()
      .as_nanos(),
    std::process::id()
  )
}

#[cfg(test)]
mod tests {
  use super::Store;
  use std::fs;

  #[test]
  fn recovery_records_are_isolated_by_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let notes = temp.path().join("notes");
    let state = temp.path().join("state");
    let project_a = temp.path().join("project-a");
    let project_b = temp.path().join("project-b");
    fs::create_dir_all(&project_a).unwrap();
    fs::create_dir_all(&project_b).unwrap();

    let first = Store::open_for_workspace(&notes, &state, &project_a).unwrap();
    let second = Store::open_for_workspace(&notes, &state, &project_b).unwrap();
    first
      .checkpoint(std::path::Path::new("draft.md"), "first", None)
      .unwrap();

    assert_eq!(first.recoveries().unwrap().len(), 1);
    assert!(second.recoveries().unwrap().is_empty());

    let note = first.create("A & B").unwrap();
    first.trash(&note.path, &note.text).unwrap();
    assert!(first.read(&note.path).is_err());
    assert!(second.trash_entries().unwrap().is_empty());
    let id = first.trash_entries().unwrap()[0].id.clone();
    assert!(second.restore(&id).is_err());
    assert!(second.purge(&id).is_err());
    first.save(&note.path, "another", None).unwrap();
    let old = first.restore(&id).unwrap();
    assert_eq!(old.text, note.text);
    assert_ne!(old.path, note.path);
    assert_eq!(first.read(&note.path).unwrap().text, "another");
    assert!(first.trash_entries().unwrap().is_empty());
    first.trash(&old.path, &old.text).unwrap();
    let id = first.trash_entries().unwrap()[0].id.clone();
    let snapshot = first.snapshot_path(&id).unwrap();
    first.purge(&id).unwrap();
    assert!(!snapshot.exists());
    assert!(first.restore(&id).is_err());
    assert!(first.trash_entries().unwrap().is_empty());

    // Simulate a pre-versioned project trash record with its legacy
    // NUL-separated project/remote/branch key.
    let old_state = temp.path().join("old-state");
    fs::create_dir_all(old_state.join("trash")).unwrap();
    fs::write(old_state.join("trash/old.md"), "legacy").unwrap();
    let db = rusqlite::Connection::open(old_state.join("recovery.sqlite3")).unwrap();
    db.execute_batch("CREATE TABLE trash (id TEXT PRIMARY KEY, workspace TEXT NOT NULL, path TEXT NOT NULL, deleted INTEGER NOT NULL);").unwrap();
    let key = format!(
      "{}\0origin\0master",
      project_a.canonicalize().unwrap().display()
    );
    db.execute("INSERT INTO trash VALUES ('old', ?1, 'file.md', 1)", [key])
      .unwrap();
    drop(db);
    let legacy = Store::open_for_workspace(&notes, &old_state, &project_a)
      .unwrap()
      .with_project_trash("origin", "master");
    let path = std::path::Path::new("file.md");
    assert!(legacy.is_trashed(path).unwrap());
    legacy.purge("old").unwrap();
    assert!(legacy.verify_hidden(path, "old", "legacy").is_ok());
    assert!(legacy.verify_hidden(path, "old", "modified").is_err());
    assert!(legacy.trash_entries().unwrap().is_empty());
  }

  #[test]
  fn pending_checkpoint_is_marked_incomplete_until_snapshot_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(&temp.path().join("notes"), &temp.path().join("state")).unwrap();
    store
      .checkpoint_pending(std::path::Path::new("draft.md"), "body", Some("old"))
      .unwrap();
    let recovery = store.recoveries().unwrap().pop().unwrap();
    assert!(!recovery.snapshot_complete);
  }
}
