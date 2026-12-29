use super::{preview, relative_path, workspace::Attachment};
use gtk::{Label, TextView, gdk, gio, glib, prelude::*};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub fn link(document: &Path, destination: &Path) -> String {
  let relative = relative_path(document.parent().unwrap_or(Path::new("")), destination);
  glib::Uri::escape_string(&relative.to_string_lossy(), Some("/"), false).to_string()
}

fn is_image(path: &Path) -> bool {
  path
    .extension()
    .and_then(|ext| ext.to_str())
    .is_some_and(|ext| {
      matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpeg" | "jpg" | "gif" | "webp" | "svg"
      )
    })
}

pub fn insert(
  buffer: &gtk::TextBuffer,
  path: &Path,
  directory: &Path,
  mut item: Attachment,
  existing: &[Attachment],
  pending: &mut Vec<Attachment>,
) -> Option<String> {
  let name = item.path.file_name()?.to_str()?;
  let stem = item.path.file_stem()?.to_str()?;
  let ext = item
    .path
    .extension()
    .and_then(|s| s.to_str())
    .map(|s| format!(".{s}"))
    .unwrap_or_default();
  let mut destination = directory.join(name);
  let mut suffix = 2;
  while let Some(other) = existing
    .iter()
    .chain(pending.iter())
    .find(|a| a.path == destination)
  {
    if other.bytes == item.bytes {
      break;
    }
    destination = directory.join(format!("{stem}-{suffix}{ext}"));
    suffix += 1;
  }
  let alt = name.replace(['[', ']', '\n', '\r', '\\'], "_");
  let prefix = if is_image(&destination) { "!" } else { "" };
  let text = format!("{prefix}[{alt}]({})", link(path, &destination));
  item.path = destination;
  if !existing
    .iter()
    .chain(pending.iter())
    .any(|other| other.path == item.path)
  {
    pending.push(item);
  }
  let before = buffer
    .selection_bounds()
    .map(|(start, _)| start)
    .unwrap_or_else(|| buffer.iter_at_offset(buffer.cursor_position()));
  Some(if before.starts_line() {
    format!("{text}\n")
  } else {
    format!("\n{text}\n")
  })
}

pub fn insert_link(buffer: &gtk::TextBuffer, text: &str) {
  buffer.begin_user_action();
  buffer.delete_selection(true, true);
  buffer.insert_at_cursor(text);
  buffer.end_user_action();
}

pub fn render<'a>(
  preview: &preview::WebPreview,
  markdown: &str,
  path: &Path,
  materials: impl Iterator<Item = &'a Attachment>,
) -> Result<(), preview::PreviewError> {
  let sources = materials
    .map(|item| (link(path, &item.path), item.bytes.as_slice()))
    .collect::<Vec<_>>();
  let images = sources
    .iter()
    .map(|(path, bytes)| (path.as_str(), *bytes))
    .collect::<Vec<_>>();
  preview.set_markdown_with_images(markdown, &images)
}

fn read_file(file: &gio::File, status: &Label, allow_files: bool) -> Option<Attachment> {
  let path = file.path()?;
  if !allow_files && !is_image(&path) {
    status.set_text("图片格式不支持");
    return None;
  }
  if !path.is_file() {
    status.set_text("请选择本地文件");
    return None;
  }
  let Ok(bytes) = std::fs::read(&path) else {
    status.set_text("无法读取文件");
    return None;
  };
  Some(Attachment {
    path: PathBuf::from(path.file_name()?),
    bytes,
  })
}

fn screenshot(texture: gdk::Texture) -> Attachment {
  Attachment {
    path: format!("clipboard-{}.png", glib::real_time()).into(),
    bytes: texture.save_to_png_bytes().as_ref().to_vec(),
  }
}

// Intercept GTK's paste action only for an image or a copied file. Native text
// paste, IME handling and the text view's undo stack remain available.
pub fn connect(
  view: &TextView,
  status: &Label,
  document_id: Rc<Cell<u64>>,
  allow_files: bool,
  attach: impl Fn(Attachment) -> bool + 'static,
) {
  let attach = Rc::new(attach);
  let target = gtk::DropTarget::new(gio::File::static_type(), gdk::DragAction::COPY);
  target.set_types(&[
    gdk::FileList::static_type(),
    gio::File::static_type(),
    gdk::Texture::static_type(),
  ]);
  let drop_status = status.clone();
  let drop_attach = Rc::clone(&attach);
  target.connect_drop(move |_, value, _, _| {
    if let Ok(texture) = value.get::<gdk::Texture>() {
      return drop_attach(screenshot(texture));
    }
    let files = if let Ok(list) = value.get::<gdk::FileList>() {
      list.files()
    } else if let Ok(file) = value.get::<gio::File>() {
      vec![file]
    } else {
      return false;
    };
    let mut handled = false;
    for file in files {
      if let Some(item) = read_file(&file, &drop_status, allow_files) {
        handled |= drop_attach(item);
      }
    }
    handled
  });
  view.add_controller(target);
  let status = status.clone();
  view.connect_paste_clipboard(move |view| {
    if !view.is_editable() {
      return;
    }
    let clipboard = view.clipboard();
    let formats = clipboard.formats();
    let image = formats.contains_type(gdk::Texture::static_type())
      || [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/bmp",
        "image/gif",
      ]
      .iter()
      .any(|mime| formats.contain_mime_type(mime));
    let files = formats.contains_type(gdk::FileList::static_type())
      || formats.contain_mime_type("text/uri-list");
    if !image && !files {
      return;
    }
    view.stop_signal_emission_by_name("paste-clipboard");
    let attach = Rc::clone(&attach);
    let status = status.clone();
    let id = Rc::clone(&document_id);
    let expected = id.get();
    let weak_view = view.downgrade();
    glib::MainContext::default().spawn_local(async move {
      let current = || {
        id.get() == expected
          && weak_view
            .upgrade()
            .is_some_and(|view| view.is_editable() && view.is_sensitive())
      };
      if image {
        let result = clipboard.read_texture_future().await;
        if !current() {
          return;
        }
        match result {
          Ok(Some(texture)) => {
            attach(screenshot(texture));
          }
          _ => status.set_text("无法读取剪贴板图片"),
        }
      } else {
        let list = clipboard
          .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT)
          .await
          .ok()
          .and_then(|v| v.get::<gdk::FileList>().ok());
        if !current() {
          return;
        }
        let files = list.map(|l| l.files()).unwrap_or_default();
        if files.is_empty() || files.iter().any(|file| file.path().is_none()) {
          if let Some(view) = weak_view.upgrade() {
            view.buffer().paste_clipboard(&clipboard, None, true);
          }
          return;
        }
        for file in files {
          if let Some(item) = read_file(&file, &status, allow_files) {
            attach(item);
          }
        }
      }
    });
  });
}
