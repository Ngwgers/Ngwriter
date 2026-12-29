use std::collections::HashMap;
use std::ffi::{c_char, c_uint, c_void};
use std::fmt;

use gtk::glib;
use gtk::glib::translate::from_glib_none;
use gtk::prelude::*;

const MD_FLAG_NOHTML: c_uint = 0x60;
const MD_FLAG_TABLES: c_uint = 0x100;
const MD_FLAG_STRIKETHROUGH: c_uint = 0x200;
const MD_FLAG_TASKLISTS: c_uint = 0x800;

#[link(name = "md4c-html")]
unsafe extern "C" {
  fn md_html(
    input: *const c_char,
    input_size: c_uint,
    process_output: Option<unsafe extern "C" fn(*const c_char, c_uint, *mut c_void)>,
    userdata: *mut c_void,
    parser_flags: c_uint,
    renderer_flags: c_uint,
  ) -> i32;
}

#[derive(Debug)]
pub enum PreviewError {
  TooLarge,
  InvalidMarkdown,
}

impl fmt::Display for PreviewError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::TooLarge => write!(f, "Markdown document exceeds preview size limit"),
      Self::InvalidMarkdown => write!(f, "Could not render Markdown preview"),
    }
  }
}

impl std::error::Error for PreviewError {}

/// Maximum input accepted for an interactive preview render.
pub const MAX_PREVIEW_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_EMBEDDED_IMAGE_BYTES: usize = 24 * 1024 * 1024;

/// Render Markdown as an HTML fragment. Raw HTML is disabled so document text
/// cannot inject markup into the preview. A host WebView must still disable
/// scripts and network access, and restrict local resources to the workspace.
pub fn render_markdown(markdown: &str) -> Result<String, PreviewError> {
  if markdown.len() > MAX_PREVIEW_BYTES || markdown.len() > c_uint::MAX as usize {
    return Err(PreviewError::TooLarge);
  }

  let mut html = String::with_capacity(markdown.len().saturating_add(128));
  let result = unsafe {
    md_html(
      markdown.as_ptr().cast(),
      markdown.len() as c_uint,
      Some(append_html),
      (&mut html as *mut String).cast(),
      MD_FLAG_NOHTML | MD_FLAG_TABLES | MD_FLAG_STRIKETHROUGH | MD_FLAG_TASKLISTS,
      0,
    )
  };

  if result == 0 {
    Ok(html)
  } else {
    Err(PreviewError::InvalidMarkdown)
  }
}

// md4c emits fixed tags and escapes literal '<' and attribute quotes under
// MD_FLAG_NOHTML. Work on these tags only, never replace text in code samples.
fn image_tag(tag: &str) -> Option<(&str, &str)> {
  tag.strip_prefix("img src=\"")?.split_once('"')
}

pub(crate) fn image_sources(html: &str) -> impl Iterator<Item = &str> {
  html
    .split('<')
    .skip(1)
    .filter_map(|tag| image_tag(tag).map(|(src, _)| src))
}

fn image_key(uri: &str) -> Option<glib::Bytes> {
  let path = glib::Uri::unescape_bytes(uri.trim_start_matches("./"), None).ok()?;
  let bytes = path.as_ref();
  if bytes.is_empty() || bytes.starts_with(b"/") || bytes.contains(&b':') || bytes.contains(&0) {
    return None;
  }
  Some(path)
}

fn offline_fragment(html: &str, images: &[(&str, &[u8])]) -> String {
  let mut remaining = MAX_EMBEDDED_IMAGE_BYTES;
  let mut available = HashMap::new();
  for &(src, bytes) in images {
    if bytes.is_empty() || bytes.len() > remaining {
      continue;
    }
    let Some(key) = image_key(src) else { continue };
    let (mime, _) = gtk::gio::content_type_guess(None::<&str>, bytes);
    if matches!(
      mime.as_str(),
      "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/svg+xml"
    ) {
      available.insert(key, (mime, bytes));
    }
  }

  let mut tags = html.split('<');
  let mut output = String::with_capacity(html.len());
  output.push_str(tags.next().unwrap_or_default());
  for tag in tags {
    if let Some((src, rest)) = image_tag(tag) {
      output.push_str("<img");
      // Count every occurrence, including repeated references to the same file.
      if !available.is_empty()
        && let Some(key) = image_key(&src.replace("&amp;", "&"))
        && let Some((mime, bytes)) = available.get(&key)
        && bytes.len() <= remaining
      {
        remaining -= bytes.len();
        output.push_str(" src=\"data:");
        output.push_str(mime);
        output.push_str(";base64,");
        output.push_str(&glib::base64_encode(bytes));
        output.push('"');
      }
      output.push_str(rest);
    } else if let Some(rest) = tag.strip_prefix("a href=\"") {
      // CSP restricts requests for subresources but not link navigation.
      output.push_str("<a data-href=\"");
      output.push_str(rest);
    } else {
      output.push('<');
      output.push_str(tag);
    }
  }
  output
}

/// Create a WebKitGTK preview widget. The native WebKit library is present on
/// supported desktops but its Rust bindings are intentionally not required.
pub struct WebPreview {
  widget: gtk::Widget,
}

impl WebPreview {
  pub fn new() -> Self {
    let raw = unsafe { webkit_web_view_new() };
    // Like other GTK widget constructors, webkit_web_view_new returns a
    // floating reference. Sink it before handing the widget to its parent.
    let widget: gtk::Widget = unsafe { from_glib_none(raw) };
    let settings = unsafe { webkit_web_view_get_settings(widget.as_ptr().cast()) };
    if !settings.is_null() {
      unsafe { webkit_settings_set_enable_javascript(settings, 0) };
    }
    Self { widget }
  }

  pub fn widget(&self) -> &gtk::Widget {
    &self.widget
  }

  pub fn set_markdown(&self, markdown: &str) -> Result<(), PreviewError> {
    self.set_markdown_with_base(markdown, None)
  }

  /// Render the supplied attachment bytes without giving WebKit filesystem access.
  pub fn set_markdown_with_images(
    &self,
    markdown: &str,
    images: &[(&str, &[u8])],
  ) -> Result<(), PreviewError> {
    self.load_fragment(&offline_fragment(&render_markdown(markdown)?, images), None)
  }

  /// A base URI names the document but never grants access to local files.
  pub fn set_markdown_with_base(
    &self,
    markdown: &str,
    base_uri: Option<&str>,
  ) -> Result<(), PreviewError> {
    self.load_fragment(
      &offline_fragment(&render_markdown(markdown)?, &[]),
      base_uri,
    )
  }

  fn load_fragment(&self, fragment: &str, base_uri: Option<&str>) -> Result<(), PreviewError> {
    let html = format!(
      "<!doctype html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta name=\"color-scheme\" content=\"light dark\"><style>
      :root {{ color-scheme: light dark; font: 16px/1.65 system-ui, -apple-system, sans-serif; }}
      * {{ box-sizing: border-box; }}
      html {{ min-height: 100%; background: Canvas; color: CanvasText; }}
      body {{ margin: 0; padding: 1.5rem clamp(1rem, 4vw, 3rem) 3rem; overflow-wrap: anywhere; }}
      body > * {{ max-width: 72ch; margin-left: auto; margin-right: auto; }}
      p, ul, ol, blockquote, pre, table {{ margin-top: 0; margin-bottom: 1rem; }}
      p {{ white-space: normal; }}
      h1, h2, h3, h4, h5, h6 {{ line-height: 1.25; margin: 1.6em auto .55em; }}
      h1 {{ font-size: 2em; }} h2 {{ font-size: 1.55em; }} h3 {{ font-size: 1.25em; }}
      a {{ color: LinkText; text-decoration-thickness: .08em; text-underline-offset: .15em; }}
      ul, ol {{ padding-left: 1.7em; }} li + li {{ margin-top: .25em; }}
      blockquote {{ margin-left: auto; margin-right: auto; padding: .1rem 1rem; border-left: 3px solid color-mix(in srgb, AccentColor 55%, transparent); color: color-mix(in srgb, CanvasText 78%, Canvas); }}
      pre {{ overflow: auto; padding: 1rem; border-radius: 10px; background: color-mix(in srgb, CanvasText 7%, Canvas); }}
      code {{ font: .9em ui-monospace, SFMono-Regular, Menlo, monospace; }}
      :not(pre) > code {{ padding: .12em .35em; border-radius: 4px; background: color-mix(in srgb, CanvasText 8%, Canvas); }}
      pre code {{ white-space: pre; }}
      hr {{ max-width: 72ch; border: 0; border-top: 1px solid color-mix(in srgb, CanvasText 18%, Canvas); margin: 1.8rem auto; }}
      table {{ display: block; width: fit-content; max-width: 100%; overflow: auto; border-collapse: collapse; }}
      th, td {{ border: 1px solid color-mix(in srgb, CanvasText 22%, Canvas); padding: .4rem .65rem; text-align: left; }}
      th {{ background: color-mix(in srgb, CanvasText 7%, Canvas); }}
      img {{ max-width: 100%; height: auto; }}
      </style></head><body>{fragment}</body></html>"
    );
    let html = std::ffi::CString::new(html).map_err(|_| PreviewError::InvalidMarkdown)?;
    let base_uri = base_uri
      .map(std::ffi::CString::new)
      .transpose()
      .map_err(|_| PreviewError::InvalidMarkdown)?;
    let base_ptr = base_uri
      .as_ref()
      .map_or(std::ptr::null(), |value| value.as_ptr());
    unsafe { webkit_web_view_load_html(self.widget.as_ptr().cast(), html.as_ptr(), base_ptr) };
    Ok(())
  }
}

impl Default for WebPreview {
  fn default() -> Self {
    Self::new()
  }
}

#[link(name = "webkitgtk-6.0")]
unsafe extern "C" {
  fn webkit_web_view_new() -> *mut gtk::ffi::GtkWidget;
  fn webkit_web_view_get_settings(view: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
  fn webkit_web_view_load_html(
    view: *mut std::ffi::c_void,
    content: *const std::ffi::c_char,
    base_uri: *const std::ffi::c_char,
  );
  fn webkit_settings_set_enable_javascript(settings: *mut std::ffi::c_void, enabled: i32);
}

unsafe extern "C" fn append_html(data: *const c_char, size: c_uint, userdata: *mut c_void) {
  if data.is_null() || userdata.is_null() || size == 0 {
    return;
  }

  let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size as usize) };
  if let Ok(fragment) = std::str::from_utf8(bytes) {
    let output = unsafe { &mut *userdata.cast::<String>() };
    output.push_str(fragment);
  }
}

/// A versioned render result lets UI code discard work that finishes after a
/// more recent edit. Versions must increase with each editor change.
#[derive(Clone, Debug)]
pub struct RenderedPreview {
  pub version: u64,
  pub html: String,
}

#[derive(Default)]
pub struct PreviewState {
  requested_version: u64,
  displayed: Option<RenderedPreview>,
}

#[cfg(test)]
mod tests {
  use super::{image_sources, offline_fragment, render_markdown};

  #[test]
  fn markdown_images_are_kept_in_the_rendered_fragment() {
    let html = render_markdown("![cover](assets/cover.png)").unwrap();
    assert!(html.contains("<img"));
    assert!(html.contains("assets/cover.png"));
    let markdown = "![封面](../图/a&b%20x.png \"图\")\n![外部](https://example.org/a.png)\n![本地](file:///private/a.png)\n![内嵌](data:image/png;base64,eA==)\n[链接](https://example.org/)\n\n`![code](assets/cover.png)`";
    let html = render_markdown(markdown).unwrap();
    assert_eq!(image_sources(&html).count(), 4);
    let png = b"\x89PNG\r\n\x1a\n";
    let offline = offline_fragment(
      &html,
      &[
        ("../%E5%9B%BE/a%26b%20x.png", png),
        ("https://example.org/a.png", png),
      ],
    );
    assert_eq!(
      image_sources(&offline).collect::<Vec<_>>(),
      ["data:image/png;base64,iVBORw0KGgo="]
    );
    assert!(offline.contains("alt=\"封面\" title=\"图\""));
    assert!(offline.contains("<img alt=\"本地\""));
    assert!(offline.contains("<code>![code](assets/cover.png)</code>"));
    assert!(!offline.contains("<a href="));
  }
}

impl PreviewState {
  pub fn request(&mut self, version: u64) {
    self.requested_version = self.requested_version.max(version);
  }

  pub fn complete(&mut self, preview: RenderedPreview) -> bool {
    if preview.version != self.requested_version {
      return false;
    }
    self.displayed = Some(preview);
    true
  }

  pub fn displayed(&self) -> Option<&RenderedPreview> {
    self.displayed.as_ref()
  }
}
