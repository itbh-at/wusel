# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 IT Beratung Hermann GmbH and contributors
#
# RPM spec for Wusel. Builds from source, in the buildroot, with no network
# access — the only thing a chroot-based build service (COPR, OBS, `mock`)
# will ever run. Source0 is the source tree (packaging/rpm/build-rpm.sh
# produces it with `git archive`); Source1 is `cargo vendor`'s output for the
# same Cargo.lock, so `%build` can pass `--offline` and mean it.
#
# build-rpm.sh remains the entry point for a local/CI build: it generates both
# sources, builds the SRPM, and rebuilds it with `rpmbuild --rebuild` — the
# same two steps a build service performs, so a spec regression is caught
# here rather than first on a submission to COPR/OBS.

# Version is injected by build-rpm.sh: rpmbuild --define "wusel_version X.Y.Z".
%global wusel_version %{?wusel_version}%{!?wusel_version:0.0.0}

# No debuginfo/-source subpackage: rpmbuild's debug extractor wants build-id
# links this project's plain `cargo build` does not produce, and a from-source
# build's debug story is a separate piece of work, not a byproduct of getting
# `dnf install` to work.
%global debug_package %{nil}

Name:           wusel
Version:        %{wusel_version}
Release:        1%{?dist}
Summary:        Virtual Nextcloud filesystem — Nextcloud, woven into your desktop

License:        Apache-2.0
URL:            https://itbh.at/
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz

ExclusiveArch:  x86_64 aarch64

BuildRequires:  rust >= 1.85
BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  make
BuildRequires:  pkgconf-pkg-config
BuildRequires:  nautilus-devel
BuildRequires:  glib2-devel
BuildRequires:  gtk4-devel
BuildRequires:  fuse3-devel
# The Dolphin plugins. By CMake name where there is one: Fedora and openSUSE
# call the packages differently.
BuildRequires:  gcc-c++
BuildRequires:  cmake
BuildRequires:  extra-cmake-modules
BuildRequires:  gettext
BuildRequires:  cmake(Qt6Core)
BuildRequires:  cmake(Qt6DBus)
BuildRequires:  cmake(Qt6Network)
BuildRequires:  cmake(Qt6Widgets)
BuildRequires:  cmake(KF6CoreAddons)
BuildRequires:  cmake(KF6I18n)
BuildRequires:  cmake(KF6KIO)

# fusermount3 (unprivileged mount) at runtime — the binary links no libfuse; it
# speaks the kernel protocol itself. libnautilus-extension comes in
# automatically, as a soname dependency of the extension in the subpackage.
Requires:       fuse3
# Each file-manager extension is its own subpackage (below), because its
# libraries are hard dependencies of whatever package holds it. The GNOME Shell search
# provider is the wusel binary answering D-Bus and needs no library; it is
# inert without its host. `Suggests` rather than `Recommends`, because dnf
# installs weak dependencies by default: on a server, a minimal install or a
# KDE machine `Recommends` drags in the GNOME stack for a mount that needs
# `fuse3` and nothing else.
Suggests:       %{name}-nautilus
Suggests:       %{name}-dolphin
Suggests:       gnome-shell

%description
Wusel makes a Nextcloud appear as an ordinary folder on Linux — VFS-first:
files are online-only by default and are fetched on access (on-demand
hydration), instead of mirroring everything locally. It needs no desktop.
Where there is one, it adds notifications, a cloud-provider entry in the file
manager's sidebar and a GNOME Shell search provider backed by Nextcloud Unified
Search — all over D-Bus, with no library dependency. Emblems and the context
menu come with %{name}-nautilus for GNOME Files and with %{name}-dolphin for
KDE Dolphin.

The mount runs as a systemd *user* service, one instance per account:
    wusel login https://cloud.example.org
    systemctl --user enable --now wusel@default
Then log out and back in so Nautilus loads the extension and GNOME Shell picks
up the search provider. See the Installation page in the documentation.

%package nautilus
Summary:        GNOME Files (Nautilus) integration for Wusel
Requires:       %{name}%{?_isa} = %{version}-%{release}
Supplements:    (%{name} and nautilus)

%description nautilus
Per-file emblems for the offline and sync state, and a "Wusel" context menu in
GNOME Files: keep files or folders offline, update them, open them in Nextcloud
and copy their internal link. A separate package so that a server or a desktop
without GNOME Files gets the mount without the file-manager libraries this
extension needs.

%package dolphin
Summary:        KDE Dolphin integration for Wusel
Requires:       %{name}%{?_isa} = %{version}-%{release}
Supplements:    (%{name} and dolphin)

%description dolphin
Per-file emblems for the offline and sync state, and a "Wusel" context menu in
KDE Dolphin: keep files or folders offline, update them, open them in Nextcloud
and copy their internal link. A separate package so that a server or a desktop
without Dolphin gets the mount without the Qt and KDE libraries these plugins
need.

%prep
# Source0 unpacks to %{name}-%{version} (built with `git archive
# --prefix=%{name}-%{version}/`); Source1 is `cargo vendor`'s own `vendor/`
# directory, added into that same tree with `-T -D -a 1` (skip the default
# unpack-and-cd, keep the directory %setup already created, just extract
# Source1 into it).
%setup -q
%setup -q -T -D -a 1

mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

%build
# A relative target dir, regardless of what the caller's shell has set
# ($CARGO_TARGET_DIR is a convenience in the dev containers, to keep the
# macOS/Linux/RPM builds from sharing one target dir over the same bind
# mount) — %install below relies on this exact, buildroot-relative path.
export CARGO_TARGET_DIR=target
cargo build --release --offline --features fuse -p wusel
make -C integration/nautilus %{?_smp_mflags}
# Plain cmake, not the %%cmake macros: Fedora's and openSUSE's differ in where
# they expect the source and the build directory.
CXXFLAGS="%{optflags}" cmake -S integration/dolphin -B target/dolphin \
    -DCMAKE_INSTALL_PREFIX=%{_prefix} -DCMAKE_INSTALL_LIBDIR=%{_lib} -DBUILD_TESTING=OFF
cmake --build target/dolphin %{?_smp_mflags}

%install
LIBDIR=%{_libdir}
install -Dm755 target/release/wusel %{buildroot}%{_bindir}/wusel
install -Dm644 packaging/rpm/wusel@.service %{buildroot}/usr/lib/systemd/user/wusel@.service
install -Dm755 integration/nautilus/libwusel-nautilus.so %{buildroot}${LIBDIR}/nautilus/extensions-4/libwusel-nautilus.so

install -d %{buildroot}%{_datadir}/icons/hicolor/scalable/emblems
install -m644 integration/nautilus/emblems/wusel-emblem-*.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/emblems/

DESTDIR=%{buildroot} cmake --install target/dolphin

install -d %{buildroot}%{_datadir}/icons/hicolor/scalable/apps
install -m644 integration/icons/at.itbh.Wusel.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/
install -d %{buildroot}%{_datadir}/icons/hicolor/symbolic/apps
install -m644 integration/icons/at.itbh.Wusel-symbolic.svg %{buildroot}%{_datadir}/icons/hicolor/symbolic/apps/

install -d %{buildroot}%{_datadir}/applications
install -d %{buildroot}%{_datadir}/dbus-1/services
install -d %{buildroot}%{_datadir}/gnome-shell/search-providers

# Search-provider launcher app + registration; the .service Exec is rewritten
# from the source default (/usr/local/bin) to the packaged path.
install -m644 integration/gnome-search/at.itbh.Wusel.desktop %{buildroot}%{_datadir}/applications/
install -m644 integration/gnome-search/wusel-search-provider.desktop %{buildroot}%{_datadir}/gnome-shell/search-providers/
sed 's#Exec=.*/wusel search-provider#Exec=%{_bindir}/wusel search-provider#' \
    integration/gnome-search/at.itbh.Wusel.SearchProvider.service \
    > %{buildroot}%{_datadir}/dbus-1/services/at.itbh.Wusel.SearchProvider.service

# Cloud-provider (Nautilus sidebar) registration for the default account —
# generated by the freshly built binary so it never drifts from the code.
# Runs the buildroot copy directly: %install is an ordinary build-machine
# shell script, not a chroot into the buildroot, so this is no different from
# running any other freshly built tool during packaging.
%{buildroot}%{_bindir}/wusel desktop install-provider --account default --dir %{buildroot}%{_datadir}/applications >/dev/null
# install-provider runs update-desktop-database, which drops a mimeinfo.cache
# in the applications dir. That is not ours to ship (Fedora's
# desktop-file-utils trigger regenerates it on install), and rpmbuild rejects
# unpackaged files — so remove it from the buildroot.
rm -f %{buildroot}%{_datadir}/applications/mimeinfo.cache

%postun
# On a real uninstall ($1 == 0, not an upgrade) remove the cloud-provider
# registrations the *binary* wrote at runtime for named accounts — the package
# never owned those, so rpm would otherwise leave them orphaned in /usr. The
# default account's file is packaged and already gone with the rest.
if [ "$1" -eq 0 ]; then
    rm -f %{_datadir}/applications/org.freedesktop.CloudProviders.wusel.*.desktop
    update-desktop-database %{_datadir}/applications >/dev/null 2>&1 || :
fi

%files
%license LICENSE
%doc README.md
%{_bindir}/wusel
# systemd user unit template (per-account instances: wusel@<account>).
# Path hardcoded so the build needs no systemd-rpm-macros for the unit-dir macro.
/usr/lib/systemd/user/wusel@.service
# App icons. The full-colour logo is the app-grid/launcher icon (`.desktop`
# Icon=); the symbolic (monochrome) one is the file-manager sidebar entry, which
# GTK re-tints to the theme foreground so it stays legible in Dark Mode.
%{_datadir}/icons/hicolor/scalable/apps/at.itbh.Wusel.svg
%{_datadir}/icons/hicolor/symbolic/apps/at.itbh.Wusel-symbolic.svg
# GNOME Shell search provider registration + its launcher app. gnome-shell
# is only Suggested (see above), so this package must own the directory
# itself rather than assume gnome-shell's own package created it — openSUSE's
# build validation (unlike Fedora's) rejects an unowned directory outright.
%{_datadir}/applications/at.itbh.Wusel.desktop
%{_datadir}/dbus-1/services/at.itbh.Wusel.SearchProvider.service
%dir %{_datadir}/gnome-shell
%dir %{_datadir}/gnome-shell/search-providers
%{_datadir}/gnome-shell/search-providers/wusel-search-provider.desktop
# Cloud-provider (Nautilus sidebar) registration for the default account.
%{_datadir}/applications/org.freedesktop.CloudProviders.wusel.default.desktop

# Icon cache and desktop database are refreshed by Fedora's own RPM file
# triggers (hicolor-icon-theme / desktop-file-utils) when files land in those
# dirs — no per-package scriptlet needed. The systemd user unit is a template
# with no system-wide preset to apply; each user enables their own instance.

%files nautilus
# Native Nautilus extension + its emblem icons.
%{_libdir}/nautilus/extensions-4/libwusel-nautilus.so
%{_datadir}/icons/hicolor/scalable/emblems/wusel-emblem-*.svg

%files dolphin
# Two Qt plugins, their emblem icons and the German menu.
%{_libdir}/qt6/plugins/kf6/overlayicon/wuseloverlay.so
%{_libdir}/qt6/plugins/kf6/kfileitemaction/wuselfileitemaction.so
%{_datadir}/icons/hicolor/scalable/emblems/wusel-dolphin-*.svg
%lang(de) %{_datadir}/locale/de/LC_MESSAGES/wusel-dolphin.mo

%changelog
* Thu Dec 31 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.6.0-1
- Show whether an unpinned folder is online-only, partial or cached
- Retry an upload refused with 423 Locked instead of parking it; new `locked`
  state (padlock emblem, Finder badge, `LOCKED` in `wusel status`)
- Announce the end of an upload and a finished delete to the file manager
- macOS (experimental): app icon; stop reimporting opened folders after a wake;
  root entry offers documentation; Debug build runs beside the release

* Mon Sep 28 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.5.0-1
- HTTP/2 over TLS; periodic sync polling and a catch-up after every notify_push reconnect
- GNOME Files integration split into its own package (wusel-nautilus) with a Wusel submenu
- `wusel web url`; the executable bit is kept locally (FUSE and macOS Finder)
- Upload correctness: no conflicted copy of your own upload; rename/remove wait for the upload
- Text merge starts from the base version; SQLite immediate transactions; safer listings
- macOS (experimental): Finder web actions, shown only where they fit the selection

* Mon Sep 14 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.4.1-1
- Judge server reachability by HTTP, not the notify_push WebSocket: a broken
  push endpoint no longer reports the server offline; an unreachable one still is
- Make re-creating an existing folder (MKCOL) idempotent so it succeeds
- Reconcile pending uploads at start-up in synchronous mode too, and resolve
  uploads whose buffer is gone instead of retrying them forever
- `wusel doctor` reports the notify_push connection and names its failure
- Experimental macOS: reconcile on reconnect, skip reimport while unreachable,
  re-signal the working set on watch reconnect, bound the engine-connect retry,
  bind the socket before engine start-up

* Mon Sep 07 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.4.0-1
- Experimental macOS support (native File Provider frontend, built from source)
- Per-file status served over the wusel-ipc socket instead of an extended attribute
- Real storage quota via statfs; Team/Group folder roots marked; opt-in notify
  hook; searchable documentation; a page comparing Wusel to the official client

* Wed Sep 02 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.3.2-1
- A permanently failed upload is now surfaced once instead of retried forever
  in silence, phantom "waiting" uploads left by a delete or rename are cleared,
  and notify_push recovers on its own after a transient discovery error.

* Wed Aug 26 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.3.1-1
- The Debian and Ubuntu packages build again; the documentation installs from
  the signed repository rather than from a downloaded file.

* Wed Aug 26 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.3.0-1
- Debian/Ubuntu and Arch packages join the Fedora RPM, built from the same
  recipes and published through the Open Build Service.
- The documentation is restructured onto the Diataxis framework.

* Mon Aug 24 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.2.2-1
- The GNOME hosts are suggested rather than recommended, so installing on a
  machine without GNOME no longer pulls in the whole desktop stack.

* Mon Aug 24 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.2.1-1
- Wusel ships its own application icon; the file-manager sidebar entry and the
  GNOME search entry no longer fall back to the generic folder-remote icon.

* Wed Aug 19 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.2.0-1
- See the Changelog page in the documentation for the full notes; in brief:
- Uploads are asynchronous: a save returns once the change is durable locally
  and the upload runs in the background, with automatic retries for transient
  failures and a parked state plus a notification for permanent ones. Set
  [sync] upload = sync for the old behaviour.
- New `wusel status`: what the mount is doing right now, by file name, including
  uploads still owed to the server. `--watch` redraws once a second.
- The desktop says when the server cannot be reached, and when it is back.
- Stopping the mount takes seconds instead of running into a systemd timeout.
- Opening a file no longer hangs when a reader arrives at a flow being given up.
- A background refresh no longer makes a read wait behind it, and a small file
  is cached once rather than on every read.
- A network hiccup at start-up no longer costs live updates for the session.
- A missing keyring entry is reported as missing, not as a broken keyring.

- Concurrency: every FUSE callback is now an intent handed to a state machine
  that decides and performs no I/O, with database readers, a single writer, and
  network and file pools underneath. 0.1.0 served one request at a time.
- Whole-file hydration is a single streamed GET instead of one range GET per
  chunk.
- Atomic saves (GNOME Text Editor and anything on g_file_replace) work: a rename
  replaces its destination and inherits its server identity, instead of failing
  with EIO and then producing a conflicted copy.
- A background listing refresh no longer makes the next caller wait for it.
- The file-manager emblem changes on every route: a file arriving in the cache
  (read, hydration or write) and a file leaving it (eviction, unpin) are both
  announced.
- The kernel is told when a file's content changed on the server, so reopening
  shows the current version rather than a cached one.
- A failed operation says what failed in the log, not only an errno.
- Pins live in <config>/pins.json instead of the state database: they survive
  `cache clear`, a rebuilt database, and a roaming home directory.
- The state database is moved off NFS/CIFS to local storage, loudly, because
  SQLite cannot lock reliably there; override with [state] db_path.
- Stale pinned files: a fifth state, an "Update now" action, and
  [sync] refresh_pinned = manual | ask | auto, where auto fetches only on an
  unmetered connection.
- [sync] open_pinned = newest | newest-unmetered | offline chooses what opening
  an outdated pinned file serves; an outdated offline copy is read-only.
- A pinned file stays readable when the server is unreachable, even if its copy
  is out of date.
- Nautilus context-menu entries are prefixed "Wusel - ".

* Tue Jul 28 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.1.0-1
- First public release: VFS-first Nextcloud mount (online-only, on-demand
  hydration, caching, pinning, write-back) with the GNOME desktop integration
  (Nautilus sidebar + emblems + pin/unpin menu, Shell search) and keyring
  credentials by default.

* Mon Jul 27 2026 Christoph D. Hermann <christoph.hermann@itbh.at> - 0.0.1-1
- Initial RPM: wusel binary, systemd user unit, Nautilus extension + emblems,
  GNOME Shell search provider, and the default cloud-provider registration.
