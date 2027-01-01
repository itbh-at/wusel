/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "statusclient.h"

#include <KOverlayIconPlugin>

#include <QUrl>

using namespace Qt::StringLiterals;

class WuselOverlayPlugin : public KOverlayIconPlugin
{
    Q_OBJECT
    Q_PLUGIN_METADATA(IID "org.kde.overlayicon.wusel")

public:
    WuselOverlayPlugin()
    {
        connect(&m_client, &Wusel::StatusClient::statusChanged, this, [this](const QString &path, const Wusel::Status &status) {
            Q_EMIT overlaysChanged(QUrl::fromLocalFile(path), overlays(status));
        });
    }

    // Called for every visible item on the GUI thread: memory only.
    QStringList getOverlays(const QUrl &url) override
    {
        if (!url.isLocalFile()) {
            return {};
        }
        return overlays(m_client.lookup(url.toLocalFile()).value_or(Wusel::Status{}));
    }

private:
    static QStringList overlays(const Wusel::Status &status)
    {
        QStringList names;
        if (!status.emblem.isEmpty()) {
            names.append("wusel-dolphin-"_L1 + status.emblem);
        }
        if (status.group) {
            names.append(u"wusel-dolphin-group-folder"_s);
        }
        return names;
    }

    Wusel::StatusClient m_client;
};

#include "overlayplugin.moc"
