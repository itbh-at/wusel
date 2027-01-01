/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "fakedaemon.h"

#include <KAbstractFileItemActionPlugin>
#include <KFileItemActions>
#include <KFileItemListProperties>
#include <KPluginFactory>

#include <QAction>
#include <QClipboard>
#include <QDBusConnection>
#include <QDesktopServices>
#include <QDir>
#include <QElapsedTimer>
#include <QGuiApplication>
#include <QMenu>
#include <QScopeGuard>
#include <QSignalSpy>
#include <QTest>

#include <sys/resource.h>
#include <unistd.h>

using namespace Qt::StringLiterals;

class FileItemActionTest : public QObject
{
    Q_OBJECT

private:
    std::unique_ptr<FakeDaemon> daemon;
    std::unique_ptr<KAbstractFileItemActionPlugin> plugin;
    std::unique_ptr<QWidget> window;
    static constexpr auto Unanswered = "Status not available yet"_L1;

    static QString pluginFile()
    {
        return qEnvironmentVariable("WUSEL_PLUGIN_ROOT") + "/kf6/kfileitemaction/wuselfileitemaction.so"_L1;
    }
    KFileItemListProperties select(const QStringList &names) const
    {
        // The daemon stand-in has no real files, so the names say what is a folder.
        KFileItemList items;
        for (const QString &name : names) {
            const QString path = name.startsWith("//"_L1) ? name.sliced(1) : daemon->root() + name;
            const bool folder = path.endsWith("folder"_L1) || path == daemon->root();
            items.append(folder ? KFileItem(QUrl::fromLocalFile(path), u"inode/directory"_s, S_IFDIR) : KFileItem(QUrl::fromLocalFile(path), u"text/plain"_s, S_IFREG));
        }
        return KFileItemListProperties(items);
    }
    QMenu *menu(const QStringList &names)
    {
        const auto actions = plugin->actions(select(names), window.get());
        return actions.isEmpty() ? nullptr : actions.constFirst()->menu();
    }
    QStringList texts(const QStringList &names)
    {
        QStringList result;
        if (const QMenu *found = menu(names)) {
            for (const QAction *action : found->actions()) {
                if (!action->isSeparator()) {
                    result.append(action->text().remove(u'&'));
                }
            }
        }
        return result;
    }
    /// For large selections, which a busy machine may not answer in time at once.
    QMenu *answeredMenu(const QStringList &names)
    {
        QMenu *found = nullptr;
        for (int attempt = 0; attempt < 20; ++attempt) {
            found = menu(names);
            if (!found || !hasUnanswered(found)) {
                break;
            }
        }
        return found;
    }
    static bool hasUnanswered(const QMenu *menu)
    {
        const auto actions = menu->actions();
        return std::any_of(actions.cbegin(), actions.cend(), [](const QAction *action) {
            return action->text().remove(u'&') == Unanswered && !action->isEnabled();
        });
    }
    void trigger(const QStringList &names, const QString &text)
    {
        trigger(menu(names), text);
    }
    void trigger(QMenu *menu, const QString &text)
    {
        QVERIFY(menu);
        for (QAction *action : menu->actions()) {
            if (action->text().remove(u'&') == text) {
                action->trigger();
                return;
            }
        }
        QFAIL(qPrintable("no action "_L1 + text));
    }

private Q_SLOTS:
    void initTestCase()
    {
        QVERIFY(QDBusConnection::sessionBus()
                    .connect(QString(), u"/at/itbh/Wusel"_s, u"at.itbh.Wusel"_s, u"FileChanged"_s, this, SLOT(onFileChanged(QString))));
    }
    void init()
    {
        daemon = std::make_unique<FakeDaemon>();
        const auto result = KPluginFactory::instantiatePlugin<KAbstractFileItemActionPlugin>(KPluginMetaData(pluginFile()));
        QVERIFY2(result, qPrintable(result.errorString));
        plugin.reset(result.plugin);
        window = std::make_unique<QWidget>();
    }
    void cleanup()
    {
        window.reset();
        plugin.reset();
    }

    void metaData()
    {
        const KPluginMetaData data(pluginFile());
        QVERIFY(data.isValid());
        QCOMPARE(data.mimeTypes(), (QStringList{u"application/octet-stream"_s, u"inode/directory"_s}));
    }

    void offeredActions_data()
    {
        QTest::addColumn<QStringList>("selection");
        QTest::addColumn<QStringList>("expected");
        const QStringList web{u"Open in Nextcloud"_s, u"Open Folder in Nextcloud"_s, u"Copy Internal Link"_s};
        const QStringList webFolder{u"Open in Nextcloud"_s, u"Copy Internal Link"_s};
        const QString pin = u"Make Available Offline"_s, unpin = u"Stop Keeping Offline"_s, update = u"Update Now"_s;

        QTest::newRow("online-only") << QStringList{u"/online-only"_s} << QStringList{pin} + web;
        QTest::newRow("cached") << QStringList{u"/cached"_s} << QStringList{pin} + web;
        QTest::newRow("pinned") << QStringList{u"/pinned"_s} << QStringList{unpin} + web;
        QTest::newRow("stale") << QStringList{u"/pinned-stale"_s} << QStringList{update, unpin} + web;
        QTest::newRow("pending") << QStringList{u"/pinned-pending"_s} << QStringList{update, unpin} + web;
        QTest::newRow("modified") << QStringList{u"/modified"_s} << web;
        QTest::newRow("folder") << QStringList{u"/folder"_s} << QStringList{pin} + webFolder;
        QTest::newRow("unknown state") << QStringList{u"/pinned-somehow"_s} << web;
        QTest::newRow("uploading") << QStringList{u"/uploading"_s} << web;
        QTest::newRow("locked") << QStringList{u"/locked"_s} << web;
        QTest::newRow("mixed") << QStringList{u"/cached"_s, u"/pinned-stale"_s} << QStringList{update, pin, unpin};
        QTest::newRow("nothing to do") << QStringList{u"/modified"_s, u"/uploading"_s} << QStringList{};
        QTest::newRow("partly outside") << QStringList{u"/cached"_s, u"//etc/passwd"_s} << QStringList{pin};
        QTest::newRow("unknown file") << QStringList{u"/nowhere"_s} << QStringList{};
        QTest::newRow("root") << QStringList{u""_s} << webFolder;
    }
    void offeredActions()
    {
        for (const char *state : {"online-only", "cached", "pinned", "pinned-stale", "pinned-pending", "modified", "uploading", "locked", "pinned-somehow"}) {
            daemon->setState(u'/' + QLatin1StringView(state), QLatin1StringView(state));
        }
        daemon->set(u"/"_s, {{u"is_dir"_s, true}});
        daemon->set(u"/folder"_s, {{u"is_dir"_s, true}});
        daemon->start();
        QFETCH(QStringList, selection);
        QTEST(texts(selection), "expected");
        const QStringList requests = daemon->takeRequests();
        for (const QString &request : requests) {
            QVERIFY2(request.startsWith("stat /"_L1), qPrintable(request));
        }
    }

    void outsideNothingIsAsked()
    {
        daemon->start();
        QVERIFY(!menu({u"//etc/passwd"_s, u"2/sibling"_s}));
        QCOMPARE(daemon->takeRequests(), QStringList{});
    }

    void silentDaemonIsLimited()
    {
        daemon->setMute(true);
        daemon->start();
        QElapsedTimer clock;
        clock.start();
        const QStringList offered = texts({u"/a"_s, u"/b"_s});
        QVERIFY2(clock.elapsed() < 200, qPrintable(QString::number(clock.elapsed())));
        // Nothing that depends on the state, which is not known.
        QCOMPARE(offered, QStringList{Unanswered});
        QVERIFY(hasUnanswered(menu({u"/a"_s, u"/b"_s})));
        const QString open = u"Open in Nextcloud"_s, reveal = u"Open Folder in Nextcloud"_s, copy = u"Copy Internal Link"_s;
        QCOMPARE(texts({u"/a"_s}), (QStringList{Unanswered, open, reveal, copy}));
        QCOMPARE(texts({u"/folder"_s}), (QStringList{Unanswered, open, copy}));
        QCOMPARE(texts({u"/a"_s, u"//etc/passwd"_s}), QStringList{Unanswered});
        daemon->stop(false);
        QVERIFY(!menu({u"/a"_s}));
    }

    void commandsReceiveNamesUnchanged()
    {
        const QStringList names{u"/a b"_s, u"/\"q\" 'x' $(touch pwned) `id`"_s, u"/-rf"_s, u"/two\nlines\n"_s, u"/Übergröße €"_s, u"/back\\slash *"_s};
        for (const QString &name : names) {
            daemon->setState(name, u"online-only"_s);
        }
        daemon->installWusel();
        daemon->start();
        trigger(names, u"Make Available Offline"_s);
        QTRY_COMPARE(daemon->calls().size(), names.size());
        for (qsizetype i = 0; i < names.size(); ++i) {
            QCOMPARE(daemon->calls()[i], (QStringList{u"pin"_s, daemon->root() + names[i]}));
        }
        const QStringList requests = daemon->takeRequests();
        QVERIFY(std::all_of(requests.cbegin(), requests.cend(), [](const QString &request) {
            return request.startsWith("stat "_L1);
        }));
    }

    /// What the daemon answered decides; what it did not answer in time is left
    /// out, and the menu says so.
    void largeSelection_data()
    {
        QTest::addColumn<int>("delay");
        QTest::newRow("quick daemon") << 0;
        QTest::newRow("slow daemon") << 2;
    }
    void largeSelection()
    {
        QFETCH(int, delay);
        QStringList names;
        for (int i = 0; i < 300; ++i) {
            names.append(u"/%1"_s.arg(i));
            daemon->setState(names.constLast(), i == 0 ? u"modified"_s : u"pinned-stale"_s);
        }
        daemon->installWusel();
        daemon->setDelay(delay);
        daemon->start();
        QMenu *found = delay ? menu(names) : answeredMenu(names);
        QVERIFY(found);
        QCOMPARE(hasUnanswered(found), delay > 0);
        trigger(found, u"Update Now"_s);
        if (delay) {
            QTRY_VERIFY(!daemon->calls().isEmpty());
            // No more calls for a while: the command is through.
            for (qsizetype before = -1; before != daemon->calls().size();) {
                before = daemon->calls().size();
                QTest::qWait(500);
            }
            QVERIFY(daemon->calls().size() < names.size() - 1);
        } else {
            QTRY_COMPARE_WITH_TIMEOUT(daemon->calls().size(), names.size() - 1, 15000);
        }
        // The daemon answers in order.
        const auto calls = daemon->calls();
        for (qsizetype i = 0; i < calls.size(); ++i) {
            QCOMPARE(calls[i], (QStringList{u"update"_s, daemon->root() + names[i + 1]}));
        }
    }

    void largePinnedSelection()
    {
        QStringList names;
        for (int i = 0; i < 300; ++i) {
            names.append(u"/%1"_s.arg(i));
            daemon->setState(names.constLast(), u"pinned"_s);
        }
        daemon->start();
        QMenu *found = answeredMenu(names);
        QVERIFY(found);
        QCOMPARE(found->actions().size(), 1);
        QCOMPARE(found->actions().constFirst()->text().remove(u'&'), u"Stop Keeping Offline"_s);
    }

    /// The command finds the account by the path, also for several at once.
    void severalAccounts()
    {
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start(u"my work"_s);
        daemon->installWusel();
        const QString path = daemon->root(u"my work"_s) + "/f"_L1;
        trigger({u'/' + path}, u"Make Available Offline"_s);
        QTRY_COMPARE(daemon->calls(), (QList<QStringList>{{u"pin"_s, path}}));
    }

    void missingProgramIsReported()
    {
        if (QFile::exists(u"/usr/bin/wusel"_s) || QFile::exists(u"/usr/local/bin/wusel"_s)) {
            QSKIP("wusel is installed on this machine");
        }
        qputenv("PATH", "/nonexistent");
        daemon->setState(u"/f"_s, u"pinned"_s);
        daemon->start();
        QSignalSpy spy(plugin.get(), &KAbstractFileItemActionPlugin::error);
        trigger({u"/f"_s}, u"Stop Keeping Offline"_s);
        QCOMPARE(spy.count(), 1);
    }

    /// One that succeeds announces its change itself.
    void failedCommandIsAnnounced()
    {
        announced.clear();
        daemon->installWusel("exit 1");
        daemon->setState(u"/f"_s, u"pinned-stale"_s);
        daemon->start();
        trigger({u"/f"_s}, u"Update Now"_s);
        QTRY_COMPARE(announced, QStringList{daemon->root() + "/f"_L1});
        QCOMPARE(daemon->calls(), (QList<QStringList>{{u"update"_s, daemon->root() + "/f"_L1}}));
    }

    /// One that fails does not keep the others from being tried.
    void failureIsReported()
    {
        daemon->installWusel("case $2 in */a) exit 1;; esac");
        const QStringList names{u"/a"_s, u"/b"_s};
        for (const QString &name : names) {
            daemon->setState(name, u"online-only"_s);
        }
        daemon->start();
        QSignalSpy spy(plugin.get(), &KAbstractFileItemActionPlugin::error);
        trigger(names, u"Make Available Offline"_s);
        QTRY_COMPARE(spy.count(), 1);
        QCOMPARE(daemon->calls().size(), names.size());
        daemon->installWusel();
        trigger({u"/b"_s}, u"Make Available Offline"_s);
        QTRY_COMPARE(daemon->calls().size(), names.size() + 1);
        QTest::qWait(200);
        QCOMPARE(spy.count(), 1);
    }

    /// More names than fit into the arguments of a program. That limit follows
    /// the one for the stack; a low one keeps the selection small enough for the
    /// daemon to answer in time.
    void hugeSelection()
    {
        rlimit before;
        QCOMPARE(getrlimit(RLIMIT_STACK, &before), 0);
        const auto restore = qScopeGuard([&] {
            setrlimit(RLIMIT_STACK, &before);
        });
        rlimit low = before;
        low.rlim_cur = 2 * 1024 * 1024;
        QCOMPARE(setrlimit(RLIMIT_STACK, &low), 0);
        QVERIFY(sysconf(_SC_ARG_MAX) <= 512 * 1024);
        const QString folder = QString(u'/' + QString(250, u'd')).repeated(8);
        QStringList names;
        for (qsizetype size = 0; size < sysconf(_SC_ARG_MAX); size += names.constLast().size()) {
            names.append(folder + u"/%1"_s.arg(names.size()));
            daemon->setState(names.constLast(), u"pinned"_s);
        }
        daemon->installWusel();
        daemon->start();
        QMenu *found = answeredMenu(names);
        QVERIFY(found);
        QVERIFY(!hasUnanswered(found));
        trigger(found, u"Stop Keeping Offline"_s);
        QTRY_COMPARE_WITH_TIMEOUT(daemon->calls().size(), names.size(), 60000);
        const auto calls = daemon->calls();
        for (qsizetype i = 0; i < names.size(); ++i) {
            QCOMPARE(calls[i], (QStringList{u"unpin"_s, daemon->root() + names[i]}));
        }
    }

    /// The emblem has to change while the download is still running.
    void runningPinIsAnnounced()
    {
        daemon->installWusel("sleep 2; : >\"$HOME/finished\"");
        daemon->setState(u"/f"_s, u"online-only"_s);
        daemon->start();
        announced.clear();
        trigger({u"/f"_s}, u"Make Available Offline"_s);
        QTRY_VERIFY_WITH_TIMEOUT(announced.contains(daemon->root() + "/f"_L1), 1500);
        QVERIFY(!QFile::exists(daemon->home() + "/finished"_L1));
        QTRY_VERIFY(QFile::exists(daemon->home() + "/finished"_L1));
    }

    void webLinks()
    {
        daemon->installWusel("echo https://cloud.example/f/1");
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start();
        const QString path = daemon->root() + "/f"_L1;
        QDesktopServices::setUrlHandler(u"https"_s, this, "onOpened");
        for (const QString &text : {u"Open in Nextcloud"_s, u"Open Folder in Nextcloud"_s}) {
            opened.clear();
            trigger({u"/f"_s}, text);
            QTRY_COMPARE(opened, QUrl(u"https://cloud.example/f/1"_s));
        }
        QDesktopServices::unsetUrlHandler(u"https"_s);
        QGuiApplication::clipboard()->clear();
        trigger({u"/f"_s}, u"Copy Internal Link"_s);
        QTRY_COMPARE(QGuiApplication::clipboard()->text(), u"https://cloud.example/f/1"_s);
        QCOMPARE(daemon->calls(), (QList<QStringList>{{u"web"_s, u"url"_s, path}, {u"web"_s, u"url"_s, u"--reveal"_s, path}, {u"web"_s, u"url"_s, path}}));

        QSignalSpy spy(plugin.get(), &KAbstractFileItemActionPlugin::error);
        for (const char *answer : {"exit 1", "echo https://cloud.example/f/1; exit 1", "echo file:///etc/passwd", "kill -9 $$"}) {
            daemon->installWusel(answer);
            QGuiApplication::clipboard()->clear();
            trigger({u"/f"_s}, u"Copy Internal Link"_s);
            QTRY_COMPARE(spy.count(), 1);
            QCOMPARE(QGuiApplication::clipboard()->text(), QString());
            spy.clear();
        }
    }

    void pluginGoesFirst()
    {
        daemon->installWusel("sleep 1; : >\"$HOME/finished\"");
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start();
        QMenu *open = menu({u"/f"_s});
        open->actions().constLast()->trigger(); // a link request is on its way
        open->actions().constFirst()->trigger(); // and so is a pin
        QTRY_COMPARE(daemon->calls().size(), 2);
        plugin.reset();
        for (QAction *action : open->actions()) {
            action->trigger();
        }
        QTRY_VERIFY(QFile::exists(daemon->home() + "/finished"_L1)); // the pin goes on
        QCOMPARE(daemon->calls().size(), 2);
    }

    /// KIO only asks plugins whose MIME types match the selection.
    void foundByKio_data()
    {
        QTest::addColumn<QStringList>("types");
        QTest::newRow("file") << QStringList{u"text/plain"_s};
        QTest::newRow("different files") << QStringList{u"text/plain"_s, u"image/png"_s};
        QTest::newRow("folder") << QStringList{u"inode/directory"_s};
        QTest::newRow("file and folder") << QStringList{u"text/plain"_s, u"inode/directory"_s};
    }
    void foundByKio()
    {
        QFETCH(QStringList, types);
        // Only ours: the system's plugins start and talk to desktop services.
        const QStringList paths = QCoreApplication::libraryPaths();
        const auto restore = qScopeGuard([&] {
            QCoreApplication::setLibraryPaths(paths);
        });
        QCoreApplication::setLibraryPaths({qEnvironmentVariable("WUSEL_PLUGIN_ROOT")});
        KFileItemList items;
        for (const QString &type : types) {
            const QString name = u"/f%1"_s.arg(items.size());
            daemon->setState(name, u"cached"_s);
            items.append(KFileItem(QUrl::fromLocalFile(daemon->root() + name), type, type.startsWith("inode"_L1) ? S_IFDIR : S_IFREG));
        }
        daemon->start();
        KFileItemActions kio;
        kio.setItemListProperties(KFileItemListProperties(items));
        QMenu target;
        kio.addActionsTo(&target, KFileItemActions::MenuActionSource::Plugins);
        const auto actions = target.actions();
        QVERIFY(std::any_of(actions.cbegin(), actions.cend(), [](const QAction *action) {
            return action->text() == "Wusel"_L1;
        }));
    }

public:
    QStringList announced;
    QUrl opened;
public Q_SLOTS:
    void onFileChanged(const QString &path)
    {
        announced.append(path);
    }
    void onOpened(const QUrl &url)
    {
        opened = url;
    }
};

QTEST_MAIN(FileItemActionTest)

#include "fileitemactiontest.moc"
