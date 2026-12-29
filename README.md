# Ngwriter

A tiny, focused note-taking app for [Ngwg](https://github.com/Ngwgers). Capture a thought in Quick Note, turn it into a Markdown post, and publish from the same workspace.

Ngwriter uses GTK 4 and Libadwaita. The interface is in Simplified Chinese. The first site adapter supports Ngwg projects using the Explo theme.

## Install

Choose the x86-64 package for your distribution from [Releases](https://github.com/Ngwgers/Ngwriter/releases). Run the matching command in the download directory.

| Distribution | Install |
| --- | --- |
| Arch Linux | `sudo pacman -U ./ngwriter-*.pkg.tar.zst` |
| Debian 13 | `sudo apt install ./ngwriter_*deb13_amd64.deb` |
| Ubuntu 26.04 | `sudo apt install ./ngwriter_*ubuntu26.04_amd64.deb` |
| Fedora 45 | `sudo dnf install ./ngwriter-*.fc45.x86_64.rpm` |
| openSUSE Tumbleweed | `sudo zypper install ./ngwriter-*.tumbleweed.x86_64.rpm` |

The floating button needs a Wayland compositor with layer shell support. Global shortcuts depend on the desktop's GlobalShortcuts portal. Each package installs the desktop entry used for shortcut registration.

## Start writing

Run `ngwriter` for local notes. To work on a site, start Ngwriter with the root of an existing Ngwg Git checkout. Quit any running instance before switching projects.

1. Put a copy of [ngwriter.yaml](data/ngwriter.yaml) next to the site's `ngwg.yaml`. Installed packages also provide the sample in `/usr/share/doc/ngwriter/`.
2. Match the collection directories and attachment templates to your site. All paths start inside Ngwg's `source_dir`. With `source_dir: source`, a directory of `updates` means `source/updates/`.
3. Check your Git remote and credentials. The sample uses `origin`. Set `git.primary_branch` to your publishing branch, such as `master`, or let Ngwriter detect it from the remote's default branch and then the checked-out branch.

```sh
ngwriter --project /path/to/site
```

Open Quick Note with the floating button. Paste text or an image, preview the result, and press Esc to hide the panel. Right-click the floating button to open the main window, manage content, or change preferences. In the writing window you can preview Markdown alongside the editor and edit front matter using fields or YAML.

Autosave keeps drafts local. An explicit save commits to a document branch. With `on_explicit_save: integrate_and_push`, Ngwriter integrates committed changes in a separate Git worktree and pushes to the configured branch. Use `commit_only` to keep commits local. A successful push confirms that Git accepted the changes. Deployment depends on your site.

Converting a document moves the original into local trash. Pushing the converted document removes its previous path from the publishing branch. Emptying a trash entry deletes the local recovery copy. It does not erase Git history.

## Build

Use a current stable Rust toolchain, a C compiler, pkg-config, Git, and development files for GTK 4.12+, Libadwaita 1.5+, GTK4 Layer Shell, WebKitGTK 6.0, MD4C with its HTML renderer, and SQLite.

```sh
cargo test --locked
cargo build --release --locked
cargo run --locked -- --project /path/to/site
```

## Package

Run one command from the repository root. Packages appear in `dist/`.

| Target | Command |
| --- | --- |
| Arch Linux | `cargo build-arch` |
| Debian 13 | `cargo build-debian` |
| Ubuntu 26.04 | `cargo build-ubuntu` |
| Fedora 45 | `cargo build-fedora` |
| openSUSE Tumbleweed | `cargo build-opensuse` |

`cargo build-deb` selects Ubuntu on Ubuntu and Debian elsewhere. `cargo build-rpm` selects Tumbleweed on Tumbleweed and Fedora elsewhere.

On a matching host, install the build dependencies, `desktop-file-utils`, `binutils`, and the native packaging tools (`base-devel`, `dpkg-dev`, or `rpm-build`). The [packaging scripts](packaging/) list the distribution-specific dependencies. Other targets build in an isolated Podman or Docker container. To use a container even on a matching host, run, for example, `NGWRITER_CONTAINER=docker cargo build-arch`.

The [release workflow](.github/workflows/release.yml) runs the same commands. A manual run builds the packages for inspection. Enable publishing on the main branch to create a release using the Cargo version, or push a matching `vX.Y.Z` tag.

## License

Copyright © 2026 0xarch. Ngwriter is distributed under [AOSL-1.0](LICENSE), a custom source-available license. Section 18 restricts access and use by Anthropic-associated parties. Read the full terms before using or redistributing the software.
