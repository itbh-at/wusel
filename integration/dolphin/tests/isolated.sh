#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 IT Beratung Hermann GmbH and contributors

# isolated.sh SESSION-CONF PROGRAM...: runs a test on a bus of its own and with a
# home of its own. The tests choose another home for each case later on, but Qt
# and the KDE libraries look around before that, and must not find the real one.
conf=$1
shift
work=$(mktemp -d) || exit 1
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir -m 700 "$work/run"
unset DISPLAY WAYLAND_DISPLAY KDE_FULL_SESSION KDE_SESSION_VERSION QT_QPA_PLATFORMTHEME
export HOME="$work" XDG_RUNTIME_DIR="$work/run"
export XDG_CONFIG_HOME="$work/.config" XDG_CACHE_HOME="$work/.cache" XDG_DATA_HOME="$work/.local/share" XDG_STATE_HOME="$work/.local/state"
export XDG_CONFIG_DIRS=/etc/xdg XDG_DATA_DIRS=/usr/local/share:/usr/share
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent
dbus-run-session --config-file="$conf" -- "$@"
