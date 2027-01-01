/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "fakedaemon.h"

#include <KOverlayIconPlugin>
#include <KPluginMetaData>

#include <QFile>
#include <QPluginLoader>
#include <QSignalSpy>
#include <QTest>

using namespace Qt::StringLiterals;

class OverlayPluginTest : public QObject
{
    Q_OBJECT

private Q_SLOTS:
    void loadsLikeInDolphin()
    {
        FakeDaemon daemon;
        daemon.set(u"/Team"_s, {{u"is_dir"_s, true}, {u"state"_s, u"pinned"_s}, {u"folder_kind"_s, u"group_folder"_s}});
        daemon.set(u"/plain"_s, {{u"is_dir"_s, true}});
        daemon.setState(u"/ä #1.txt"_s, u"cached"_s);
        daemon.start();

        const QString file = qEnvironmentVariable("WUSEL_PLUGIN_ROOT") + "/kf6/overlayicon/wuseloverlay.so"_L1;
        QVERIFY(KPluginMetaData(file, KPluginMetaData::AllowEmptyMetaData).isValid());
        QPluginLoader loader(file);
        auto *plugin = qobject_cast<KOverlayIconPlugin *>(loader.instance());
        QVERIFY2(plugin, qPrintable(loader.errorString()));

        const auto url = [&](const QString &name) {
            return QUrl::fromLocalFile(daemon.root() + name);
        };
        QMap<QUrl, QStringList> seen;
        connect(plugin, &KOverlayIconPlugin::overlaysChanged, this, [&](const QUrl &item, const QStringList &overlays) {
            QCOMPARE(plugin->getOverlays(item), overlays); // the cache is up to date
            seen.insert(item, overlays);
        });
        const QStringList cached{u"wusel-dolphin-cached"_s};
        const QStringList team{u"wusel-dolphin-pinned"_s, u"wusel-dolphin-group-folder"_s};
        for (const QString &name : {u"/Team"_s, u"/plain"_s, u"/ä #1.txt"_s}) {
            QCOMPARE(plugin->getOverlays(url(name)), QStringList{});
        }
        QVERIFY(seen.isEmpty());
        QTRY_COMPARE(seen.size(), 2);
        QCOMPARE(seen.value(url(u"/Team"_s)), team);
        QCOMPARE(seen.value(url(u"/ä #1.txt"_s)), cached);
        QCOMPARE(plugin->getOverlays(url(u"/plain"_s)), QStringList{});
        QCOMPARE(plugin->getOverlays(QUrl(u"sftp://host/Wusel/x"_s)), QStringList{});

        // Every emblem the build renames has to exist.
        for (const char *name : {"cloud", "cached", "partial", "pinned", "pinned-pending", "pinned-stale", "modified", "uploading", "sync-error", "locked", "group-folder"}) {
            QVERIFY2(QFile::exists(QStringLiteral(EMBLEMS "/wusel-emblem-%1.svg").arg(QLatin1StringView(name))), name);
        }

        FakeDaemon::emitFileChanged(daemon.root() + "/Team"_L1); // leave work pending
        QVERIFY(loader.unload());
        QTest::qWait(300);
    }
};

QTEST_GUILESS_MAIN(OverlayPluginTest)

#include "overlayplugintest.moc"
