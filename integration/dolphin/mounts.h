/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#pragma once

#include <QList>
#include <QString>

#include <optional>

namespace Wusel
{

/// One mount a daemon of this user has recorded.
struct Mount {
    QString account; ///< "default" for the implicit account
    QString root; ///< absolute path, no trailing slash
    QString socket;
    bool operator==(const Mount &) const = default;
};

/// Reads the marker files in the state directory. Never touches a mount.
QList<Mount> discoverMounts();

/// The path as the daemon knows it ("/" for the root itself), or nothing if
/// @p path is not at or below @p root. Whole path components, purely lexical.
std::optional<QString> relativePath(const QString &root, const QString &path);

/// Asks every file manager to look at the emblem of @p path again, with the
/// signal that the daemon and the command line tool send.
void announceChange(const QString &path);

}
