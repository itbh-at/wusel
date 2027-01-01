<!-- SPDX-License-Identifier: Apache-2.0 -->
# Wusel plugins for KDE Dolphin

Two plugins that bring the integration of the [Nautilus extension](../nautilus)
to Dolphin on Plasma 6. Emblems, menu entries and the rules for them are the same;
the emblem icons are taken from there at build time.

- **Emblems** (`overlayplugin.cpp`, a `KOverlayIconPlugin`): one per file state,
  plus the mark for Team/Group folders.
- **Context menu** (`fileitemaction.cpp`, a `KAbstractFileItemActionPlugin`): a
  *Wusel* submenu whose entries run the `wusel` command. It is looked for on the
  `PATH`, then in `/usr/local/bin`, `/usr/bin` and `~/.local/bin`.

Both ask the daemon over its status socket and know nothing else about Wusel.
Without a daemon, and outside the mounts, they add nothing.

| File | What it does |
|---|---|
| `mounts.cpp` | finds the mounts and their sockets; sends `FileChanged` |
| `connection.cpp` | speaks the framed protocol without blocking; reconnects |
| `statusclient.cpp` | the cache: lists folders with `enumerate`, follows `FileChanged` |
| `po/` | the menu in German |

## Build & install

Qt 6.4 and KDE Frameworks 6.0 or newer. Development packages:

- Fedora: `sudo dnf install gcc-c++ cmake extra-cmake-modules gettext qt6-qtbase-devel kf6-kcoreaddons-devel kf6-ki18n-devel kf6-kio-devel`
- Debian/Ubuntu: `sudo apt install g++ cmake extra-cmake-modules gettext qt6-base-dev libkf6coreaddons-dev libkf6i18n-dev libkf6kio-dev`

From the root of the repository:

```sh
cmake -S integration/dolphin -B target/dolphin
cmake --build target/dolphin
ctest --test-dir target/dolphin -j3 --output-on-failure
sudo cmake --install target/dolphin
```

Then close all Dolphin windows; the next one loads the plugins. The context menu
can be switched off in Dolphin under *Configure Dolphin → Context Menu*.

The tests need `dbus-run-session`. They bring a stand-in for the daemon, a session
bus and a home directory of their own, and touch neither a running Wusel nor the
desktop.

## Notes

- Dolphin asks for overlays while it draws, so `StatusClient::lookup()` answers
  from memory only and reports the rest through `statusChanged()`.
- KIO wants the menu entries at once. The menu plugin therefore waits for the
  daemon, but for no more than 100 ms however many files are selected. Files that
  have not answered by then get no offline actions; a disabled entry says so.
- A folder too large for one frame is never answered; after three attempts its
  entries are asked for one by one.
- Emblems follow `FileChanged` only. What the daemon does not announce shows up
  late, as in the Nautilus extension: a pinned file whose new version was noticed
  by opening its folder, the folder a file was moved out of, and the start of an
  edit to a cached file.
