/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "mounts.h"

#include <QDBusConnection>
#include <QDBusMessage>
#include <QDir>
#include <QFile>

using namespace Qt::StringLiterals;

namespace Wusel
{

// Same derivation as wusel_core's config.rs.
static QString stateDir()
{
    const QString xdg = qEnvironmentVariable("XDG_STATE_HOME");
    return (xdg.isEmpty() ? QDir::homePath() + "/.local/state"_L1 : xdg) + "/wusel"_L1;
}

QList<Mount> discoverMounts()
{
    const QString state = stateDir();
    const QString runtime = qEnvironmentVariable("XDG_RUNTIME_DIR");
    const QString sockets = runtime.isEmpty() ? state : runtime + "/wusel"_L1;

    QList<Mount> mounts;
    const auto add = [&](const QString &account, const QString &dir) {
        QFile marker(dir + "/mountpoint"_L1);
        if (!marker.open(QIODevice::ReadOnly)) {
            return;
        }
        const QString text = QFile::decodeName(marker.read(8192).trimmed());
        const QString root = QDir::cleanPath(text);
        if (text.startsWith(u'/') && root != "/"_L1) {
            mounts.append({account, root, "%1/ipc-%2.sock"_L1.arg(sockets, account)});
        }
    };
    add(u"default"_s, state);
    const QString accounts = state + "/accounts"_L1;
    const QStringList names = QDir(accounts).entryList(QDir::Dirs | QDir::NoDotAndDotDot);
    for (const QString &name : names) {
        add(name, accounts + u'/' + name);
    }
    return mounts;
}

std::optional<QString> relativePath(const QString &root, const QString &path)
{
    if (!path.startsWith(root)) {
        return std::nullopt;
    }
    if (path.size() == root.size()) {
        return u"/"_s;
    }
    if (path.at(root.size()) != u'/') {
        return std::nullopt;
    }
    return path.sliced(root.size());
}

void announceChange(const QString &path)
{
    QDBusMessage signal = QDBusMessage::createSignal(u"/at/itbh/Wusel"_s, u"at.itbh.Wusel"_s, u"FileChanged"_s);
    signal << path;
    QDBusConnection::sessionBus().send(signal);
}

}
