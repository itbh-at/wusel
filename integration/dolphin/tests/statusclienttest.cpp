/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "fakedaemon.h"
#include "statusclient.h"

#include <QDir>
#include <QJsonDocument>
#include <QSignalSpy>
#include <QTest>

using namespace Qt::StringLiterals;
using namespace std::chrono_literals;
using Wusel::Status;
using Wusel::StatusClient;

class StatusClientTest : public QObject
{
    Q_OBJECT

private:
    // The real ratios, about ten times faster.
    const Wusel::Timing fast{.coalesce = 30ms, .slow = 250ms, .timeout = 400ms, .backoff = 30ms, .retry = 100ms, .rescan = 100ms};
    std::unique_ptr<FakeDaemon> daemon;

    QString at(const QString &path) const
    {
        return daemon->root() + path;
    }
    static QString emblem(StatusClient &client, const QString &path)
    {
        const auto status = client.lookup(path);
        return status ? status->emblem : u"?"_s;
    }

    /// What a file manager shows: it asks once and then relies on the signals.
    struct View {
        explicit View(StatusClient &client)
            : client(client)
        {
            QObject::connect(&client, &StatusClient::statusChanged, &context, [this](const QString &path, const Status &status) {
                shown[path] = status.emblem;
            });
        }
        void open(const QString &path)
        {
            const auto status = client.lookup(path);
            shown[path] = status ? status->emblem : QString();
        }
        StatusClient &client;
        QObject context;
        QHash<QString, QString> shown;
    };

private Q_SLOTS:
    void init()
    {
        daemon = std::make_unique<FakeDaemon>();
    }

    void relativePaths()
    {
        const QString root = u"/home/u/Wusel"_s;
        QCOMPARE(Wusel::relativePath(root, root), u"/"_s);
        QCOMPARE(Wusel::relativePath(root, u"/home/u/Wusel/a b/ü"_s), u"/a b/ü"_s);
        QVERIFY(!Wusel::relativePath(root, u"/home/u/Wusel2/x"_s));
        QVERIFY(!Wusel::relativePath(root, u"/home/u"_s));
    }

    void parsing()
    {
        const auto parse = [](const char *json) {
            return Wusel::parseStatus(QJsonDocument::fromJson(json).object());
        };
        QCOMPARE(parse(R"({"state":"pinned-stale","folder_kind":"group_folder"})"), (Status{u"pinned-stale"_s, true}));
        QCOMPARE(parse(R"({"state":"locked"})"), (Status{u"locked"_s, false}));
        QCOMPARE(parse(R"({"state":"from-the-future","x":[1]})"), Status{});
        QCOMPARE(parse(R"({"is_dir":true,"folder_kind":"plain"})"), Status{});
        QCOMPARE(parse(R"({"is_dir":true,"folder_state":"partial"})"), (Status{u"partial"_s, false}));
        QCOMPARE(parse(R"({"state":"pinned","folder_state":"partial"})"), (Status{u"pinned"_s, false}));
        QCOMPARE(parse(R"({"state":7,"folder_state":null})"), Status{});
    }

    void discovery()
    {
        QVERIFY(Wusel::discoverMounts().isEmpty());
        daemon->start();
        FakeDaemon *shared = daemon.get();
        QDir().mkpath(shared->home() + "/state/wusel/accounts/work"_L1);
        QFile marker(shared->home() + "/state/wusel/accounts/work/mountpoint"_L1);
        QVERIFY(marker.open(QIODevice::WriteOnly));
        marker.write("/mnt/Büro\n");
        marker.close();

        auto mounts = Wusel::discoverMounts();
        QCOMPARE(mounts.size(), 2);
        QCOMPARE(mounts[0], (Wusel::Mount{u"default"_s, shared->root(), shared->home() + "/run/wusel/ipc-default.sock"_L1}));
        QCOMPARE(mounts[1], (Wusel::Mount{u"work"_s, u"/mnt/Büro"_s, shared->home() + "/run/wusel/ipc-work.sock"_L1}));

        qunsetenv("XDG_RUNTIME_DIR");
        QCOMPARE(Wusel::discoverMounts()[0].socket, shared->home() + "/state/wusel/ipc-default.sock"_L1);
    }

    void largeFolderIsListedOnce()
    {
        constexpr int count = 3000;
        for (int i = 0; i < count; ++i) {
            daemon->setState(u"/big/%1"_s.arg(i), i % 2 ? u"cached"_s : u"online-only"_s);
            daemon->setState(u"/other/%1"_s.arg(i), u"pinned"_s);
        }
        daemon->start();
        StatusClient client(fast);
        QSignalSpy spy(&client, &StatusClient::statusChanged);
        const auto lookupAll = [&](const QString &folder) {
            int hits = 0;
            for (int i = 0; i < count; ++i) {
                hits += client.lookup(at(u"/%1/%2"_s.arg(folder).arg(i))).has_value();
            }
            return hits;
        };
        QCOMPARE(lookupAll(u"big"_s), 0);
        QCOMPARE(spy.count(), 0); // nothing from within the lookup
        QTRY_COMPARE(spy.count(), count);
        QCOMPARE(daemon->takeRequests(), QStringList{u"enumerate /big"_s});

        QCOMPARE(lookupAll(u"other"_s), 0);
        QTRY_COMPARE(spy.count(), 2 * count);
        for (int round = 0; round < 3; ++round) {
            QCOMPARE(lookupAll(u"big"_s), count);
            QCOMPARE(lookupAll(u"other"_s), count);
        }
        QCOMPARE(daemon->takeRequests(), QStringList{u"enumerate /other"_s});
        QCOMPARE(emblem(client, at(u"/big/1"_s)), u"cached"_s);
    }

    void cacheIsBounded()
    {
        for (int folder = 0; folder < 9; ++folder) {
            for (int i = 0; i < 3000; ++i) {
                daemon->setState(u"/%1/%2"_s.arg(folder).arg(i), u"cached"_s);
            }
        }
        daemon->start();
        StatusClient client(fast);
        for (int folder = 0; folder < 9; ++folder) {
            const QString path = at(u"/%1/0"_s.arg(folder));
            client.lookup(path);
            QTRY_COMPARE(emblem(client, path), u"cached"_s);
        }
        daemon->takeRequests();
        QCOMPARE(emblem(client, at(u"/8/1"_s)), u"cached"_s); // recent: kept
        QCOMPARE(emblem(client, at(u"/0/1"_s)), u"?"_s); // oldest: gone
        QTRY_COMPARE(emblem(client, at(u"/0/1"_s)), u"cached"_s);
        QCOMPARE(daemon->takeRequests(), QStringList{u"enumerate /0"_s});
    }

    void rootAndNewFilesUseStat()
    {
        daemon->set(u"/"_s, {{u"is_dir"_s, true}, {u"folder_kind"_s, u"group_folder"_s}});
        daemon->setState(u"/a"_s, u"cached"_s);
        daemon->start();
        StatusClient client(fast);
        client.lookup(daemon->root());
        client.lookup(at(u"/a"_s));
        QTRY_VERIFY(client.lookup(daemon->root()) && client.lookup(at(u"/a"_s)));
        QVERIFY(client.lookup(daemon->root())->group);
        auto requests = daemon->takeRequests();
        requests.removeDuplicates();
        requests.sort();
        QCOMPARE(requests, (QStringList{u"enumerate /"_s, u"stat /"_s}));

        daemon->setState(u"/new"_s, u"online-only"_s);
        QCOMPARE(emblem(client, at(u"/new"_s)), u"?"_s);
        QTRY_COMPARE(emblem(client, at(u"/new"_s)), u"online-only"_s);
        QVERIFY(!daemon->takeRequests().contains(u"enumerate /"_s));
    }

    void outsideIsIgnored()
    {
        daemon->start();
        StatusClient client(fast);
        QVERIFY(!client.lookup(daemon->root() + "2/x"_L1));
        QVERIFY(!client.lookup(u"/etc/passwd"_s));
        QTest::qWait(300);
        QCOMPARE(daemon->takeRequests(), QStringList{});
    }

    void signalsAreCoalesced()
    {
        daemon->set(u"/d"_s, {{u"is_dir"_s, true}});
        daemon->setState(u"/d/f"_s, u"online-only"_s);
        daemon->start();
        StatusClient client(fast);
        client.lookup(at(u"/d"_s));
        client.lookup(at(u"/d/f"_s));
        QTRY_COMPARE(emblem(client, at(u"/d/f"_s)), u"online-only"_s);
        QTRY_VERIFY(client.lookup(at(u"/d"_s)));
        daemon->takeRequests();

        QSignalSpy spy(&client, &StatusClient::statusChanged);
        daemon->setState(u"/d/f"_s, u"cached"_s);
        for (int i = 0; i < 50; ++i) {
            FakeDaemon::emitFileChanged(at(u"/d/f"_s));
        }
        QCOMPARE(emblem(client, at(u"/d/f"_s)), u"online-only"_s); // old value stays
        QTRY_COMPARE(spy.count(), 1);
        QCOMPARE(spy[0][0].toString(), at(u"/d/f"_s));
        QCOMPARE(emblem(client, at(u"/d/f"_s)), u"cached"_s);
        QCOMPARE(daemon->takeRequests(), QStringList{u"stat /d/f"_s});
        // The folder around it follows on the slower timer.
        daemon->set(u"/d"_s, {{u"is_dir"_s, true}, {u"folder_state"_s, u"cached"_s}});
        QTRY_COMPARE(emblem(client, at(u"/d"_s)), u"cached"_s);
        QCOMPARE(daemon->takeRequests(), QStringList{u"stat /d"_s});

        FakeDaemon::emitFileChanged(at(u"/d/f"_s)); // nothing new
        QTest::qWait(400);
        QCOMPARE(spy.count(), 2);
    }

    void pinnedFolderRefreshesItsContent()
    {
        daemon->set(u"/d"_s, {{u"is_dir"_s, true}});
        daemon->set(u"/d/e"_s, {{u"is_dir"_s, true}});
        daemon->setState(u"/d/e/f"_s, u"online-only"_s);
        daemon->start();
        StatusClient client(fast);
        client.lookup(at(u"/d/e/f"_s));
        QTRY_COMPARE(emblem(client, at(u"/d/e/f"_s)), u"online-only"_s);
        daemon->set(u"/d"_s, {{u"is_dir"_s, true}, {u"state"_s, u"pinned"_s}});
        daemon->setState(u"/d/e/f"_s, u"pinned"_s);
        FakeDaemon::emitFileChanged(at(u"/d"_s));
        QTRY_COMPARE(emblem(client, at(u"/d/e/f"_s)), u"pinned"_s);
    }

    void removedFilesLoseTheirEmblem()
    {
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start();
        StatusClient client(fast);
        client.lookup(at(u"/f"_s));
        QTRY_COMPARE(emblem(client, at(u"/f"_s)), u"cached"_s);
        QSignalSpy spy(&client, &StatusClient::statusChanged);
        daemon->remove(u"/f"_s);
        FakeDaemon::emitFileChanged(at(u"/f"_s));
        QTRY_COMPARE(spy.count(), 1);
        QCOMPARE(spy[0][1].value<Status>(), Status{});
    }

    void restart_data()
    {
        QTest::addColumn<bool>("clean");
        QTest::newRow("clean exit") << true;
        QTest::newRow("crash") << false;
    }
    void restart()
    {
        QFETCH(bool, clean);
        daemon->setState(u"/f"_s, u"online-only"_s);
        daemon->setState(u"/g"_s, u"cached"_s);
        daemon->start();
        StatusClient client(fast);
        client.lookup(at(u"/f"_s));
        client.lookup(at(u"/g"_s));
        QTRY_COMPARE(emblem(client, at(u"/g"_s)), u"cached"_s);

        QSignalSpy spy(&client, &StatusClient::statusChanged);
        daemon->stop(clean);
        QTest::qWait(200);
        QCOMPARE(spy.count(), 2); // no daemon, no emblems
        spy.clear();
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start();
        // Without another lookup: the views do not ask again by themselves.
        QTRY_COMPARE(spy.count(), 2);
        QCOMPARE(emblem(client, at(u"/f"_s)), u"cached"_s);
        QCOMPARE(emblem(client, at(u"/g"_s)), u"cached"_s);
    }

    void daemonStartsLater()
    {
        daemon->setState(u"/f"_s, u"cached"_s);
        StatusClient client(fast);
        QSignalSpy spy(&client, &StatusClient::statusChanged);
        QVERIFY(!client.lookup(at(u"/f"_s)));
        daemon->start();
        QTRY_COMPARE(spy.count(), 1);
    }

    void silentDaemon()
    {
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->setMute(true);
        daemon->start();
        StatusClient client(fast);
        QElapsedTimer clock;
        clock.start();
        client.lookup(at(u"/f"_s));
        QVERIFY(clock.elapsed() < 50);
        QTest::qWait(100);
        QCOMPARE(daemon->takeRequests(), QStringList{u"enumerate /"_s});
        daemon->setMute(false);
        QTRY_COMPARE(emblem(client, at(u"/f"_s)), u"cached"_s); // after a timeout
    }

    void lostStatIsRepeated_data()
    {
        QTest::addColumn<bool>("timeout");
        QTest::addColumn<bool>("isNew");
        QTest::newRow("timeout") << true << false;
        QTest::newRow("timeout, new file") << true << true;
        QTest::newRow("error") << false << false;
        QTest::newRow("error, new file") << false << true;
    }
    void lostStatIsRepeated()
    {
        QFETCH(bool, timeout);
        QFETCH(bool, isNew);
        daemon->setState(u"/f"_s, u"online-only"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/f"_s));
        QTRY_COMPARE(view.shown[at(u"/f"_s)], u"online-only"_s);

        const QString name = isNew ? u"/new"_s : u"/f"_s;
        timeout ? daemon->setMute(true) : daemon->setFailing(u"stat"_s);
        daemon->setState(name, u"cached"_s);
        isNew ? view.open(at(name)) : FakeDaemon::emitFileChanged(at(name));
        QTest::qWait(600);
        QVERIFY(daemon->takeRequests().contains("stat "_L1 + name));
        QCOMPARE(view.shown[at(name)], isNew ? QString() : u"online-only"_s);
        timeout ? daemon->setMute(false) : daemon->setFailing({});
        QTRY_COMPARE(view.shown[at(name)], u"cached"_s);
        QTest::qWait(1000);
        daemon->takeRequests();
        QTest::qWait(1000);
        QCOMPARE(daemon->takeRequests(), QStringList{}); // and then it is over
    }

    void longOutage_data()
    {
        QTest::addColumn<bool>("timeout");
        QTest::addColumn<bool>("restarted");
        QTest::newRow("silent") << true << false;
        QTest::newRow("silent, then restarted") << true << true;
        QTest::newRow("errors") << false << false;
    }
    void longOutage()
    {
        QFETCH(bool, timeout);
        QFETCH(bool, restarted);
        daemon->setState(u"/f"_s, u"cached"_s);
        timeout ? daemon->setMute(true) : daemon->setFailing(u"enumerate"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/f"_s));
        QTest::qWait(timeout ? 5000 : 2500);
        const auto attempts = daemon->takeRequests().size();
        QVERIFY2(attempts >= 5 && attempts <= 15, qPrintable(QString::number(attempts)));
        daemon->setMute(false);
        daemon->setFailing({});
        if (restarted) {
            daemon->stop(false);
            daemon->start();
        }
        QTRY_COMPARE_WITH_TIMEOUT(view.shown[at(u"/f"_s)], u"cached"_s, 8000);
    }

    /// The restart falls into the pause before reconnecting after a timeout.
    void restartAfterTimeoutIsNoticed()
    {
        daemon->setState(u"/f"_s, u"online-only"_s);
        daemon->start();
        Wusel::Timing timing = fast;
        timing.backoff = 500ms;
        StatusClient client(timing);
        View view(client);
        view.open(at(u"/f"_s));
        QTRY_COMPARE(view.shown[at(u"/f"_s)], u"online-only"_s);
        daemon->setMute(true);
        client.lookup(at(u"/other"_s));
        QTest::qWait(600);
        daemon->stop(false);
        daemon->setMute(false);
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start();
        QTRY_COMPARE(view.shown[at(u"/f"_s)], u"cached"_s);
    }

    void goneAndBack_data()
    {
        QTest::addColumn<QString>("signalled");
        QTest::addColumn<bool>("announced");
        QTest::newRow("file") << u"/d/f"_s << true;
        QTest::newRow("folder listed again") << u"/d"_s << true;
        QTest::newRow("failed lookup in the daemon") << u"/d/f"_s << false;
    }
    void goneAndBack()
    {
        QFETCH(QString, signalled);
        QFETCH(bool, announced);
        daemon->set(u"/d"_s, {{u"is_dir"_s, true}});
        daemon->setState(u"/d/f"_s, u"cached"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/d/f"_s));
        QTRY_COMPARE(view.shown[at(u"/d/f"_s)], u"cached"_s);
        daemon->remove(u"/d/f"_s);
        FakeDaemon::emitFileChanged(at(signalled));
        QTRY_COMPARE(view.shown[at(u"/d/f"_s)], QString());
        if (announced) {
            QTest::qWait(1000);
        }
        daemon->setState(u"/d/f"_s, u"pinned"_s);
        if (announced) {
            FakeDaemon::emitFileChanged(at(u"/d/f"_s));
        }
        QTRY_COMPARE(view.shown[at(u"/d/f"_s)], u"pinned"_s);
    }

    void removedFileIsNotAskedForForever()
    {
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/f"_s));
        QTRY_COMPARE(view.shown[at(u"/f"_s)], u"cached"_s);
        daemon->remove(u"/f"_s);
        FakeDaemon::emitFileChanged(at(u"/f"_s));
        QTRY_COMPARE(view.shown[at(u"/f"_s)], QString());
        QTest::qWait(2500);
        daemon->takeRequests();
        QTest::qWait(2000);
        QCOMPARE(daemon->takeRequests(), QStringList{});
    }

    void manyFoldersAfterRestart()
    {
        constexpr int count = 80;
        const auto file = [](int i) {
            return u"/%1/f"_s.arg(i);
        };
        for (int i = 0; i < count; ++i) {
            daemon->setState(file(i), u"online-only"_s);
        }
        daemon->start();
        StatusClient client(fast);
        View view(client);
        for (int i = 0; i < count; ++i) {
            view.open(at(file(i)));
        }
        const auto showing = [&](const QString &state) {
            return std::count(view.shown.cbegin(), view.shown.cend(), state);
        };
        QTRY_COMPARE(showing(u"online-only"_s), count);
        daemon->stop(false);
        for (int i = 0; i < count; ++i) {
            daemon->setState(file(i), u"cached"_s);
        }
        daemon->takeRequests();
        daemon->start();
        QTRY_COMPARE(showing(u"cached"_s), count);
        QVERIFY(daemon->takeRequests().size() <= count + 5);
    }

    /// More than is kept without having been asked for; the first tab is still open.
    void manyEntriesViewed()
    {
        daemon->setState(u"/first/a"_s, u"online-only"_s);
        daemon->setState(u"/first/b"_s, u"uploading"_s);
        for (int folder = 0; folder < 8; ++folder) {
            for (int i = 0; i < 3000; ++i) {
                daemon->setState(u"/%1/%2"_s.arg(folder).arg(i), u"cached"_s);
            }
        }
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/first/a"_s));
        view.open(at(u"/first/b"_s));
        for (int folder = 0; folder < 8; ++folder) {
            for (int i = 0; i < 3000; ++i) {
                view.open(at(u"/%1/%2"_s.arg(folder).arg(i)));
            }
            QTRY_COMPARE(view.shown[at(u"/%1/0"_s.arg(folder))], u"cached"_s);
        }
        QCOMPARE(view.shown[at(u"/first/a"_s)], u"online-only"_s);
        daemon->setState(u"/first/a"_s, u"pinned"_s);
        daemon->setState(u"/first/b"_s, u"cached"_s);
        FakeDaemon::emitFileChanged(at(u"/first/a"_s));
        FakeDaemon::emitFileChanged(at(u"/first/b"_s));
        QTRY_COMPARE(view.shown[at(u"/first/a"_s)], u"pinned"_s);
        QTRY_COMPARE(view.shown[at(u"/first/b"_s)], u"cached"_s);
    }

    /// What no longer fits is taken off the views rather than left to go stale.
    void beyondTheLimitEmblemsAreWithdrawn()
    {
        constexpr int count = 21000;
        for (int folder = 0; folder < 5; ++folder) {
            for (int i = 0; i < count; ++i) {
                daemon->setState(u"/%1/%2"_s.arg(folder).arg(i), u"cached"_s);
            }
        }
        daemon->start();
        Wusel::Timing timing = fast;
        timing.timeout = 15s;
        StatusClient client(timing);
        View view(client);
        for (int folder = 0; folder < 5; ++folder) {
            for (int i = 0; i < count; ++i) {
                view.open(at(u"/%1/%2"_s.arg(folder).arg(i)));
            }
            QTRY_COMPARE_WITH_TIMEOUT(view.shown[at(u"/%1/0"_s.arg(folder))], u"cached"_s, 15000);
        }
        QTRY_COMPARE(view.shown[at(u"/0/0"_s)], QString());
        QCOMPARE(view.shown[at(u"/1/0"_s)], u"cached"_s);
    }

    /// "wusel pin" sets the pin, downloads, and names only the folder at the end.
    void finishedFolderRefreshesAllBelow_data()
    {
        QTest::addColumn<QString>("folder");
        QTest::addColumn<QString>("before");
        QTest::addColumn<QString>("after");
        QTest::newRow("pinned") << u"pinned"_s << u"pinned-pending"_s << u"pinned"_s;
        QTest::newRow("freed") << QString() << u"cached"_s << u"online-only"_s;
    }
    void finishedFolderRefreshesAllBelow()
    {
        QFETCH(QString, folder);
        QFETCH(QString, before);
        QFETCH(QString, after);
        daemon->setState(u"/d"_s, folder);
        daemon->setState(u"/d/e"_s, folder);
        daemon->setState(u"/d/g"_s, before);
        daemon->setState(u"/d/e/f"_s, before);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        for (const QString &path : {u"/d"_s, u"/d/g"_s, u"/d/e/f"_s}) {
            view.open(at(path));
        }
        QTRY_COMPARE(view.shown[at(u"/d/g"_s)], before);
        QTRY_COMPARE(view.shown[at(u"/d/e/f"_s)], before);
        daemon->setState(u"/d/g"_s, after);
        daemon->setState(u"/d/e/f"_s, after);
        FakeDaemon::emitFileChanged(at(u"/d"_s));
        QTRY_COMPARE(view.shown[at(u"/d/g"_s)], after);
        QTRY_COMPARE(view.shown[at(u"/d/e/f"_s)], after);
    }

    /// The daemon hangs up on a listing beyond the frame size, every time.
    void folderTooLargeToList()
    {
        daemon->setState(u"/huge/f"_s, u"cached"_s);
        daemon->setState(u"/d/f"_s, u"pinned"_s);
        daemon->setTooLarge(u"/huge"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/d/f"_s));
        QTRY_COMPARE(view.shown[at(u"/d/f"_s)], u"pinned"_s);
        view.open(at(u"/huge/f"_s));
        QTRY_COMPARE(view.shown[at(u"/huge/f"_s)], u"cached"_s);
        QTRY_COMPARE(view.shown[at(u"/d/f"_s)], u"pinned"_s);
        QTest::qWait(500);
        daemon->takeRequests();
        QSignalSpy spy(&client, &StatusClient::statusChanged);
        QTest::qWait(1500);
        QCOMPARE(spy.count(), 0); // and the others are left in peace
        QCOMPARE(daemon->takeRequests(), QStringList{});

        daemon->setState(u"/huge/f"_s, u"modified"_s);
        FakeDaemon::emitFileChanged(at(u"/huge/f"_s));
        QTRY_COMPARE(view.shown[at(u"/huge/f"_s)], u"modified"_s);
        daemon->setState(u"/huge/new"_s, u"cached"_s);
        view.open(at(u"/huge/new"_s));
        QTRY_COMPARE(view.shown[at(u"/huge/new"_s)], u"cached"_s);
    }

    /// Another account takes over the folder of one that has ended.
    void folderChangesAccount()
    {
        const auto mark = [&](const QString &account) {
            const QString state = daemon->home() + "/state/wusel/accounts/"_L1 + account;
            QDir().mkpath(state);
            QFile marker(state + "/mountpoint"_L1);
            QVERIFY(marker.open(QIODevice::WriteOnly));
            marker.write(QFile::encodeName(daemon->root()));
        };
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/f"_s));
        QTRY_COMPARE(view.shown[at(u"/f"_s)], u"cached"_s);
        daemon->stop();
        QTRY_COMPARE(view.shown[at(u"/f"_s)], QString());
        daemon->setState(u"/f"_s, u"pinned"_s);
        daemon->start(u"work"_s);
        mark(u"work"_s);
        QTRY_COMPARE(view.shown[at(u"/f"_s)], u"pinned"_s);
    }

    /// Errors before it do not make a single "not found" final.
    void notFoundAfterErrorsIsNotFinal()
    {
        daemon->setState(u"/f"_s, u"online-only"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/f"_s));
        QTRY_COMPARE(view.shown[at(u"/f"_s)], u"online-only"_s);
        daemon->setFailing(u"stat"_s);
        daemon->takeRequests();
        FakeDaemon::emitFileChanged(at(u"/f"_s));
        QStringList requests;
        QTRY_VERIFY_WITH_TIMEOUT((requests += daemon->takeRequests()).size() >= 5, 8000);
        daemon->remove(u"/f"_s);
        daemon->setFailing({});
        QTRY_COMPARE(view.shown[at(u"/f"_s)], QString());
        daemon->setState(u"/f"_s, u"cached"_s);
        QTRY_COMPARE_WITH_TIMEOUT(view.shown[at(u"/f"_s)], u"cached"_s, 8000);
    }

    /// A move is not announced; the file turns up in a folder already listed.
    void newFileRefreshesTheFoldersAbove()
    {
        daemon->set(u"/d"_s, {{u"is_dir"_s, true}, {u"folder_state"_s, u"online-only"_s}});
        daemon->setState(u"/d/f"_s, u"online-only"_s);
        daemon->start();
        StatusClient client(fast);
        View view(client);
        view.open(at(u"/d"_s));
        view.open(at(u"/d/f"_s));
        QTRY_COMPARE(view.shown[at(u"/d"_s)], u"online-only"_s);
        QTRY_COMPARE(view.shown[at(u"/d/f"_s)], u"online-only"_s);
        daemon->setState(u"/d/moved"_s, u"cached"_s);
        daemon->set(u"/d"_s, {{u"is_dir"_s, true}, {u"folder_state"_s, u"partial"_s}});
        view.open(at(u"/d/moved"_s));
        QTRY_COMPARE(view.shown[at(u"/d"_s)], u"partial"_s);
    }

    void mountBelowTheFileSystemRoot()
    {
        const QString state = daemon->home() + "/state/wusel"_L1;
        daemon->set(u"/"_s, {{u"is_dir"_s, true}, {u"folder_state"_s, u"cached"_s}});
        daemon->start();
        QFile marker(state + "/mountpoint"_L1);
        QVERIFY(marker.open(QIODevice::WriteOnly | QIODevice::Truncate));
        marker.write("/wusel-test-mount");
        marker.close();
        StatusClient client(fast);
        View view(client);
        const QString root = u"/wusel-test-mount"_s;
        view.open(root);
        QTRY_COMPARE(view.shown[root], u"cached"_s);
        daemon->stop(false);
        QTRY_COMPARE(view.shown[root], QString());
    }

    void brokenFrames()
    {
        daemon->setState(u"/f"_s, u"cached"_s);
        daemon->setBroken(true);
        daemon->start();
        StatusClient client(fast);
        client.lookup(at(u"/f"_s));
        QTest::qWait(1000);
        const auto attempts = daemon->takeRequests().size();
        QVERIFY2(attempts >= 1 && attempts <= 8, qPrintable(QString::number(attempts)));
        QCOMPARE(emblem(client, at(u"/f"_s)), u"?"_s);
    }

    void unusualNames()
    {
        const QStringList names{u"/a b"_s, u"/\"quoted\" 'x'"_s, u"/-rf"_s, u"/two\nlines"_s, u"/Übergröße €"_s, u"/back\\slash"_s, u"/100% #?"_s};
        for (const QString &name : names) {
            daemon->setState(name, u"cached"_s);
        }
        daemon->start();
        StatusClient client(fast);
        for (const QString &name : names) {
            client.lookup(at(name));
        }
        for (const QString &name : names) {
            QTRY_COMPARE(emblem(client, at(name)), u"cached"_s);
        }
    }
};

QTEST_GUILESS_MAIN(StatusClientTest)

#include "statusclienttest.moc"
