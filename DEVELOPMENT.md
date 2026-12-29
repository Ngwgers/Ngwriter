# Ngwriter Development Guide

Ngwriter is a writing workspace for Ngwg projects. Its interface should help people capture and manage writing with little setup, while the project configuration controls where content and attachments belong.

## Product principles

### Design for experience, not prior knowledge

Assume that people do not read source code and rarely read documentation before trying the application. They rely on familiar patterns and on what the interface makes obvious. Use the language of a writing task, not internal names such as `source_prefix`, `front matter`, or `collection` as the only explanation.

The interface is the first thing a user experiences. A broad feature set or internally rigorous implementation does not compensate for a confusing or unattractive first interaction. Make the primary writing path clear, calm, and visually coherent before adding secondary controls.

### Minimize effort in the moment

People cannot move the pointer instantly or enter dozens of keystrokes at once. Keep frequent actions near the current focus, make the main action easy to reach, and avoid workflows that require repeated navigation between windows or panels. Support keyboard use, but do not make a long sequence of shortcuts the only efficient path.

Avoid repeated work. Reuse project defaults, existing metadata, and the current document context. In particular, users should not have to write or repair the same front matter for every document. Generate required metadata when creating a document and provide ordinary form controls for common edits. Keep raw Markdown/YAML available for advanced cases without making it the default route.

### Explain choices where they are made

Show a short, human-readable explanation beside a setting or action when its effect is not obvious. Prefer a resolved example such as “New updates are saved in `source/updates`” over presenting a configuration key by itself. Use accessible labels and useful defaults; do not rely on placeholder text as the only label.

## Writing and metadata

- Creating a document should ask only for information that cannot be derived safely from the selected project, content type, or current date.
- Generate front matter from the selected content type's configured required fields and defaults. Do not make users type YAML delimiters, keys, or values that the application can provide.
- Present common metadata as labeled controls. Keep uncommon or adapter-specific metadata available without crowding the quick-writing path.
- Editing a document should preserve metadata fields the current form does not understand. Provide a source-editing route for advanced YAML changes and for cases where preserving formatting or comments requires it.
- Clearly distinguish the document title, filename, publication date, and body. Do not make users infer which field controls which result.
- Keep the editor focused on the body when metadata is already represented by controls. Make the metadata source accessible without requiring it to remain mixed into the visible writing area.
- Autosave may preserve local work, but an explicit Save action is the user-visible trigger for the configured Git integration and push workflow. Communicate local-save and sync states separately.

## Project configuration and paths

Ngwriter's `ngwriter.yaml` uses Ngwg's configured `source_dir` as the base for collection creation directories, attachment directories, and source-identification prefixes. These values are relative paths below `source_dir`; they do not include the `source_dir` itself.

For example, when `ngwg.yaml` contains `source_dir: source`:

| Setting | Value | Resolved meaning |
| --- | --- | --- |
| `collections.updates.create.directory` | `updates` | New updates are written under `source/updates` |
| `collections.updates.create.attachments` | `_assets/updates/{slug}` | Update attachments are stored under `source/_assets/updates/<slug>` |
| `collections.posts.identify.source_prefix` | `_posts` | Existing posts are identified under `source/_posts/**` |

`create.directory` chooses the destination for newly created documents. It is not a full path from the project root. `create.attachments` chooses an attachment location using the same base and may contain document template values such as `{slug}`. `identify.source_prefix` helps classify existing source files; it does not choose a creation directory.

The UI should show users the resolved location and explain the relationship to `source_dir`. Configuration validation should report the setting name, the resolved path, and the actionable reason for an error. Avoid displaying an unexplained raw key or template as the only guidance.

## Desktop integration

The global-shortcuts portal requires the host application to be registered. The application ID must match the desktop entry ID in `data/org.ngwriter.Ngwriter.desktop`, and the entry must be installed in an `applications/` directory discoverable by the desktop environment. A development build without an installed desktop entry should show an actionable error; compiling portal support does not mean shortcuts are registered.

## Interaction and accessibility

- Keep the most common actions available from the current writing context. Do not require users to close an editor to discover the next likely action.
- Use progressive disclosure for infrequent options while keeping labels and state visible when those options are open.
- Ensure actions work with both pointer and keyboard input. Hover may reveal actions but must not be the only way to discover or activate them.
- Make hit targets, focus order, and shortcut labels consistent with GTK and Libadwaita conventions.
- Preserve drafts and the current editing position when a panel or window is dismissed. Escape should have a predictable meaning and must not silently discard writing.
- Distinguish saved locally, committed, integrating, pushing, pushed, and failed states with text or icons as well as color.
- Prefer inline feedback near the action that caused it. Avoid transient messages as the sole place where important failure details can be found.

## Verification

For non-GUI changes, run the narrowest relevant check first, then the Ngwriter test suite when shared behavior changes. Test configuration examples with a temporary or workspace-local Ngwg project and verify both the configured value and its resolved path.

Ngwriter is a desktop GUI application. Have the user perform manual interaction checks for layout, keyboard behavior, pointer travel, visual hierarchy, and writing flow. Do not access the host GUI or run automated GUI interaction unless the user explicitly authorizes it.

