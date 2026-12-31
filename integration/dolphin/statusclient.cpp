/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "statusclient.h"

#include "connection.h"

#include <QDBusConnection>
#include <QDir>
#include <QJsonArray>

#include <algorithm>

using namespace Qt::StringLiterals;

namespace Wusel
{

// Entries that were only listed along: beyond this the least recently used
// folders lose theirs. A single larger folder stays complete while it is in use;
// the frame size bounds it.
constexpr qsizetype MaxListed = 20000;
// Entries that were asked for may still be on display, and are needed to keep
// that up to date. Only beyond this whole folders go, and their emblems too.
constexpr qsizetype MaxAsked = 100000;
constexpr qsizetype MaxUnmatched = 4096;
// How many folders are listed again at once, for example after a restart. The
// others follow in groups of this size.
constexpr qsizetype MaxRefreshedFolders = 32;
// After this many failures reconnecting is no longer a reason to try at once.
constexpr int MaxQuickFailures = 5;
// The daemon says "not found" for whatever it cannot look up, for example
// without a network, so that is only believed after a while. With the default
// timing these are about 35 minutes for a folder and 75 seconds for a file.
constexpr int MaxFolderNotFound = 12;
constexpr int MaxFileNotFound = 5;
// A listing that exceeds the frame size is never answered: the daemon hangs up.
// After this many the entries are asked for one by one.
constexpr int MaxUnanswered = 3;
// How many missing files per folder are remembered when it is listed again.
constexpr int MaxMissing = 1000;

/// The pause after the given number of failures: doubles up to a limit, which is
/// low for a daemon in trouble and high for something that may be gone for good.
static std::chrono::milliseconds retryDelay(std::chrono::milliseconds first, int failures, bool notFound)
{
    return first * std::min(1 << std::min(failures - 1, 10), notFound ? 64 : 6);
}

static QString parentOf(const QString &path)
{
    return path.left(std::max<qsizetype>(path.lastIndexOf(u'/'), 1));
}

static QString nameOf(const QString &path)
{
    return path.sliced(path.lastIndexOf(u'/') + 1);
}

static QString join(const QString &folder, const QString &name)
{
    return (folder.endsWith(u'/') ? folder : folder + u'/') + name;
}

static bool isPinned(const Status &status)
{
    return status.emblem.startsWith("pinned"_L1);
}

static void startIfIdle(QTimer &timer)
{
    if (!timer.isActive()) {
        timer.start();
    }
}

Status parseStatus(const QJsonObject &object)
{
    static const QStringList known{u"online-only"_s,
                                   u"cached"_s,
                                   u"pinned"_s,
                                   u"pinned-pending"_s,
                                   u"pinned-stale"_s,
                                   u"modified"_s,
                                   u"uploading"_s,
                                   u"sync-error"_s,
                                   u"locked"_s,
                                   u"partial"_s};
    // An unpinned folder has no state of its own, but says what of it is here.
    QString state = object.value("state"_L1).toString();
    if (state.isEmpty()) {
        state = object.value("folder_state"_L1).toString();
    }
    const auto index = known.indexOf(state);
    return {index < 0 ? QString() : known.at(index), object.value("folder_kind"_L1).toString() == "group_folder"_L1};
}

StatusClient::StatusClient(const Timing &timing, QObject *parent)
    : QObject(parent)
    , m_timing(timing)
{
    for (QTimer *timer : {&m_retryTimer, &m_changedTimer, &m_slowTimer, &m_scanTimer}) {
        timer->setSingleShot(true);
    }
    m_changedTimer.setInterval(timing.coalesce);
    m_slowTimer.setInterval(timing.slow);
    connect(&m_retryTimer, &QTimer::timeout, this, &StatusClient::retry);
    connect(&m_changedTimer, &QTimer::timeout, this, &StatusClient::flushChanged);
    connect(&m_slowTimer, &QTimer::timeout, this, &StatusClient::flushSlow);
    connect(&m_scanTimer, &QTimer::timeout, this, &StatusClient::scan);

    // Any sender: the daemon and the command line tool both emit it.
    QDBusConnection::sessionBus()
        .connect(QString(), u"/at/itbh/Wusel"_s, u"at.itbh.Wusel"_s, u"FileChanged"_s, u"s"_s, this, SLOT(onFileChanged(QString)));
    scan();
}

// --- Cache -------------------------------------------------------------------

std::optional<Status> StatusClient::lookup(const QString &rawPath)
{
    const QString path = QDir::cleanPath(rawPath);
    if (!mountFor(path)) {
        // Perhaps of a mount that came up after the last scan.
        if (m_unmatched.size() < MaxUnmatched) {
            m_unmatched.append(path);
        }
        if (!m_scanTimer.isActive()) {
            m_scanTimer.start(std::max(std::chrono::milliseconds(0), m_timing.rescan - std::chrono::milliseconds(m_lastScan.elapsed())));
        }
        return std::nullopt;
    }

    const QString parent = parentOf(path);
    if (!m_folders.contains(parent)) {
        trim(parent);
    }
    Folder &folder = m_folders[parent];
    folder.lastUsed = ++m_clock;
    Entry &entry = folder.entries[nameOf(path)];
    entry.asked = true;
    const bool listable = !folder.loaded && mountFor(parent);
    if (listable && !folder.loading) {
        load(parent);
    }
    if (entry.known) {
        return entry.status;
    }
    if (!listable) {
        change(path); // newer than the listing, or the mount root itself
        if (folder.loaded && mountFor(parent)) {
            // Perhaps moved here, which is not announced: the folders above may
            // look different now.
            m_slow.insert(path);
            startIfIdle(m_slowTimer);
        }
    }
    return std::nullopt;
}

const StatusClient::Served *StatusClient::mountFor(const QString &path) const
{
    const auto it = std::find_if(m_mounts.cbegin(), m_mounts.cend(), [&](const Served &served) {
        return relativePath(served.mount.root, path).has_value();
    });
    return it == m_mounts.cend() ? nullptr : &*it;
}

StatusClient::Entry *StatusClient::find(const QString &path)
{
    const auto folder = m_folders.find(parentOf(path));
    if (folder == m_folders.end()) {
        return nullptr;
    }
    const auto entry = folder->second.entries.find(nameOf(path));
    return entry == folder->second.entries.end() ? nullptr : &*entry;
}

void StatusClient::trim(const QString &keep)
{
    struct Usage {
        quint64 lastUsed;
        QString path;
        qsizetype asked;
        qsizetype listed;
    };
    QList<Usage> usages;
    qsizetype asked = 0;
    qsizetype listed = 0;
    for (const auto &[path, folder] : m_folders) {
        const qsizetype count = std::count_if(folder.entries.cbegin(), folder.entries.cend(), [](const Entry &entry) {
            return entry.asked;
        });
        usages.append({folder.lastUsed, path, count + 1, folder.entries.size() - count});
        asked += usages.constLast().asked;
        listed += usages.constLast().listed;
    }
    if (asked <= MaxAsked && listed <= MaxListed) {
        return;
    }
    std::sort(usages.begin(), usages.end(), [](const Usage &a, const Usage &b) {
        return a.lastUsed < b.lastUsed;
    });
    for (const Usage &usage : std::as_const(usages)) {
        if (usage.path == keep) {
            continue;
        }
        if (asked > MaxAsked) {
            drop(usage.path);
            asked -= usage.asked;
            listed -= usage.listed;
        } else if (listed > MaxListed && usage.listed > 0) {
            Folder &folder = m_folders[usage.path];
            folder.entries.removeIf([](QHash<QString, Entry>::iterator entry) {
                return !entry->asked;
            });
            folder.loaded = false;
            listed -= usage.listed;
        }
    }
}

/// Forgets a folder. Changes in it go unnoticed from now on, so views had better
/// show nothing.
void StatusClient::drop(const QString &path)
{
    const auto it = m_folders.find(path);
    if (it == m_folders.end()) {
        return;
    }
    QStringList shown;
    for (auto entry = it->second.entries.cbegin(); entry != it->second.entries.cend(); ++entry) {
        if (entry->asked && entry->status != Status{}) {
            shown.append(join(path, entry.key()));
        }
    }
    m_folders.erase(it);
    if (!shown.isEmpty()) { // the caller may be inside a lookup
        QTimer::singleShot(0, this, [this, shown] {
            notify(shown);
        });
    }
}

void StatusClient::notify(const QStringList &paths)
{
    for (const QString &path : paths) {
        const Entry *entry = find(path);
        Q_EMIT statusChanged(path, entry ? entry->status : Status{});
    }
}

// --- Mounts ------------------------------------------------------------------

void StatusClient::scan()
{
    m_lastScan.start();
    const QList<Mount> found = discoverMounts();
    for (const Mount &mount : found) {
        const auto known = std::find_if(m_mounts.begin(), m_mounts.end(), [&](const Served &served) {
            // The same account, or one that is gone and left its folder to this one.
            return served.mount.account == mount.account
                || (served.mount.root == mount.root && std::none_of(found.cbegin(), found.cend(), [&](const Mount &other) {
                        return other.account == served.mount.account;
                    }));
        });
        const bool replaces = known != m_mounts.end();
        if (replaces) {
            if (known->mount == mount) {
                continue;
            }
            const Served old = *known;
            m_mounts.erase(known);
            old.connection->disconnect(this);
            old.connection->deleteLater();
            forget(old.mount.root);
        }
        auto *connection = new Connection(mount.socket, m_timing.timeout, m_timing.backoff, this);
        connect(connection, &Connection::lost, this, [this, connection] {
            onLost(connection);
        });
        connect(connection, &Connection::restored, this, [this, connection] {
            onRestored(connection);
        });
        m_mounts.append({mount, connection});
        if (replaces) { // the views do not ask again by themselves
            refreshFolders([&mount](const QString &folder) {
                return relativePath(mount.root, folder) || folder == parentOf(mount.root);
            });
        }
    }

    const QStringList unmatched = std::exchange(m_unmatched, {});
    for (const QString &path : unmatched) {
        if (mountFor(path)) {
            lookup(path);
        }
    }
}

/// Drops everything known about a mount, and takes its emblems off the views.
void StatusClient::forget(const QString &root)
{
    QStringList cleared;
    for (auto &[path, folder] : m_folders) {
        if (!relativePath(root, path) && path != parentOf(root)) {
            continue;
        }
        folder.loaded = folder.loading = false;
        for (auto it = folder.entries.begin(); it != folder.entries.end(); ++it) {
            const QString full = join(path, it.key());
            if (!relativePath(root, full)) {
                continue;
            }
            if (it->asked && it->status != Status{}) {
                cleared.append(full);
            }
            it->status = {};
            it->known = false;
        }
    }
    notify(cleared);
}

/// Without a daemon there is no status, so nothing is drawn. The views do not ask
/// again by themselves; onRestored() brings their emblems back.
void StatusClient::onLost(Connection *connection)
{
    scan();
    const auto served = std::find_if(m_mounts.cbegin(), m_mounts.cend(), [&](const Served &candidate) {
        return candidate.connection == connection;
    });
    if (served != m_mounts.cend()) {
        forget(QString(served->mount.root));
    }
}

void StatusClient::onRestored(Connection *connection)
{
    scan();
    for (const Served &served : std::as_const(m_mounts)) {
        if (served.connection == connection) {
            const QString root = served.mount.root;
            refreshFolders([&root](const QString &folder) {
                return relativePath(root, folder) || folder == parentOf(root);
            });
            return;
        }
    }
}

// --- Queries -----------------------------------------------------------------

void StatusClient::load(const QString &folder)
{
    const Served *served = mountFor(folder);
    const auto it = m_folders.find(folder);
    if (it == m_folders.end()) {
        return;
    }
    it->second.retryAt = QDeadlineTimer::Forever;
    if (!served) {
        return;
    }
    if (it->second.unlistable) {
        it->second.loaded = true;
        it->second.loading = false;
        for (auto entry = it->second.entries.cbegin(); entry != it->second.entries.cend(); ++entry) {
            if (entry->asked) {
                stat(join(folder, entry.key()));
            }
        }
        return;
    }
    it->second.loading = true;
    served->connection->request(u"enumerate"_s, *relativePath(served->mount.root, folder), [this, folder](const Connection::Reply &reply) {
        onListing(folder, reply);
    });
}

void StatusClient::onListing(const QString &path, const std::optional<QJsonObject> &reply)
{
    const auto it = m_folders.find(path);
    if (it == m_folders.end()) {
        return;
    }
    Folder &folder = it->second;
    if (!reply || !reply->value("entries"_L1).isArray()) {
        const bool notFound = reply && reply->value("error"_L1) == "not_found"_L1;
        folder.unanswered = reply ? 0 : folder.unanswered + 1;
        if (folder.unanswered >= MaxUnanswered) {
            folder.unlistable = true;
            folder.failures = folder.notFound = 0;
            load(path);
            return;
        }
        ++folder.failures;
        folder.notFound = notFound ? folder.notFound + 1 : 0;
        folder.loading = folder.notFound < MaxFolderNotFound;
        if (folder.loading) {
            const auto delay = retryDelay(m_timing.retry, folder.failures, notFound);
            folder.retryAt.setRemainingTime(delay);
            folder.justFailed.setRemainingTime(m_timing.retry);
            retryIn(delay);
        } else {
            drop(path);
        }
        return;
    }
    folder.loading = false;
    folder.loaded = true;
    folder.failures = folder.notFound = folder.unanswered = 0;

    QStringList changed;
    const QHash<QString, Entry> old = std::exchange(folder.entries, {});
    const QJsonArray children = reply->value("entries"_L1).toArray();
    folder.entries.reserve(children.size());
    for (const QJsonValue &value : children) {
        const QJsonObject child = value.toObject();
        const QString name = child.value("name"_L1).toString();
        const Entry before = old.value(name);
        Entry &entry = folder.entries[name];
        entry = {.status = parseStatus(child), .known = true, .asked = before.asked};
        if (entry.status == before.status) {
            continue;
        }
        if (entry.asked) {
            changed.append(join(path, name));
        }
        if (before.known && isPinned(before.status) != isPinned(entry.status)) {
            m_subtrees.insert(join(path, name));
            startIfIdle(m_slowTimer);
        }
    }
    int missing = 0;
    for (auto gone = old.cbegin(); gone != old.cend(); ++gone) {
        if (!gone->asked || folder.entries.contains(gone.key())) {
            continue;
        }
        const QString full = join(path, gone.key());
        if (!gone->known && !gone->missing) { // newer than the listing
            folder.entries.insert(gone.key(), *gone);
            change(full);
            continue;
        }
        if (gone->status != Status{}) {
            changed.append(full);
        }
        if (++missing <= MaxMissing) { // it may come back under the same name
            folder.entries.insert(gone.key(), {.asked = true, .missing = true});
        }
    }
    trim(path);
    notify(changed);
}

void StatusClient::stat(const QString &path)
{
    if (const Served *served = mountFor(path)) {
        served->connection->request(u"stat"_s, *relativePath(served->mount.root, path), [this, path](const Connection::Reply &reply) {
            onStat(path, reply);
        });
    }
}

void StatusClient::onStat(const QString &path, const std::optional<QJsonObject> &reply)
{
    if (reply && reply->value("error"_L1) == "not_found"_L1) {
        Entry *entry = find(path);
        if (!entry || !entry->asked) {
            if (entry) {
                m_folders[parentOf(path)].entries.remove(nameOf(path));
            }
            m_failed.remove(path);
            return;
        }
        // Stays on record: a view shows it, and it may come back.
        const Entry before = std::exchange(*entry, {.asked = true, .missing = true});
        repeatStat(path, true);
        if (before.status != Status{}) {
            notify({path});
        }
        return;
    }
    if (!reply || reply->value("kind"_L1) != "node"_L1) {
        repeatStat(path, false); // a passing failure; keep what is shown
        return;
    }
    m_failed.remove(path);
    Entry &entry = m_folders[parentOf(path)].entries[nameOf(path)];
    const Entry before = entry;
    entry = {.status = parseStatus(*reply), .known = true, .asked = before.asked};

    // A folder that was pinned or unpinned changes everything below it.
    if (before.known && isPinned(before.status) != isPinned(entry.status)) {
        m_subtrees.insert(path);
        startIfIdle(m_slowTimer);
    }
    if (entry.asked && entry.status != before.status) {
        notify({path});
    }
}

/// The signal that led to a request comes only once, so the request must not get lost.
void StatusClient::repeatStat(const QString &path, bool notFound)
{
    FailedStat &failed = m_failed[path];
    ++failed.failures;
    failed.notFound = notFound ? failed.notFound + 1 : 0;
    if (failed.notFound >= MaxFileNotFound) {
        m_failed.remove(path);
        return;
    }
    const auto delay = retryDelay(m_timing.retry, failed.failures, notFound);
    failed.retryAt.setRemainingTime(delay);
    retryIn(delay);
}

void StatusClient::retryIn(std::chrono::milliseconds delay)
{
    if (!m_retryTimer.isActive() || m_retryTimer.remainingTimeAsDuration() > delay) {
        m_retryTimer.start(delay);
    }
}

void StatusClient::retry()
{
    QDeadlineTimer next(QDeadlineTimer::Forever);
    QStringList folders;
    for (const auto &[path, folder] : m_folders) {
        if (folder.retryAt.hasExpired()) {
            folders.append(path);
        } else {
            next = std::min(next, folder.retryAt);
        }
    }
    for (const QString &folder : std::as_const(folders)) {
        load(folder);
    }
    for (auto it = m_failed.begin(); it != m_failed.end();) {
        if (!it->retryAt.hasExpired()) {
            next = std::min(next, it->retryAt);
        } else if (isWanted(it.key())) {
            it->retryAt = QDeadlineTimer::Forever;
            stat(it.key());
        } else {
            it = m_failed.erase(it);
            continue;
        }
        ++it;
    }
    if (!next.isForever()) {
        retryIn(std::chrono::ceil<std::chrono::milliseconds>(next.remainingTimeAsDuration()));
    }
}

/// Whether anything is known about @p path or, if it is a folder, below it.
bool StatusClient::isWanted(const QString &path)
{
    return mountFor(path) && (find(path) || std::any_of(m_folders.cbegin(), m_folders.cend(), [&](const auto &folder) {
        return relativePath(path, folder.first).has_value();
    }));
}

/// Lists the matching folders again, the last viewed ones first; drops those
/// that nobody looked at.
void StatusClient::refreshFolders(const std::function<bool(const QString &)> &matches)
{
    QList<std::pair<quint64, QString>> hits;
    for (const auto &[path, folder] : m_folders) {
        if (matches(path)) {
            hits.append({folder.lastUsed, path});
        }
    }
    std::sort(hits.begin(), hits.end(), std::greater<>());
    for (qsizetype i = 0; i < hits.size(); ++i) {
        const auto &[lastUsed, path] = hits.at(i);
        if (lastUsed == 0) {
            m_folders.erase(path);
        } else if (i >= MaxRefreshedFolders && mountFor(path)) {
            const auto delay = m_timing.retry * (i / MaxRefreshedFolders);
            Folder &folder = m_folders[path];
            folder.loaded = false; // whoever looks at it now does not wait
            folder.retryAt.setRemainingTime(delay);
            retryIn(delay);
        } else if (mountFor(path)) {
            // A listing that keeps failing may be what ends the connection, so
            // that must not be what triggers the next one.
            const Folder &folder = m_folders[path];
            if (folder.failures < MaxQuickFailures || folder.justFailed.hasExpired()) {
                load(path);
            }
        } else { // the folder around a mount: only the root itself is ours
            const QStringList names = m_folders[path].entries.keys();
            for (const QString &name : names) {
                stat(join(path, name));
            }
        }
    }
}

// --- Changes -----------------------------------------------------------------

void StatusClient::onFileChanged(const QString &path)
{
    const QString clean = QDir::cleanPath(path);
    m_failed.remove(clean); // news, so start counting again
    change(clean);
    if (mountFor(clean)) {
        m_slow.insert(clean);
        startIfIdle(m_slowTimer);
    }
}

void StatusClient::change(const QString &path)
{
    if (mountFor(path)) {
        m_changed.insert(path);
        startIfIdle(m_changedTimer);
    }
}

void StatusClient::flushChanged()
{
    const QSet<QString> changed = std::exchange(m_changed, {});
    QHash<QString, QStringList> byFolder;
    for (const QString &path : changed) {
        if (isWanted(path)) {
            byFolder[parentOf(path)].append(path);
        }
    }
    for (auto it = byFolder.cbegin(); it != byFolder.cend(); ++it) {
        const auto folder = m_folders.find(it.key());
        const qsizetype size = folder == m_folders.end() ? 0 : folder->second.entries.size();
        // One listing costs the daemon about as much as asking for every entry.
        if (size > 0 && it->size() > 8 && it->size() * 4 > size && mountFor(it.key())) {
            load(it.key());
            continue;
        }
        for (const QString &path : *it) {
            stat(path);
        }
    }
}

void StatusClient::flushSlow()
{
    const QSet<QString> changed = std::exchange(m_slow, {});
    const QSet<QString> subtrees = std::exchange(m_subtrees, {});
    // Changes on the server are announced for each file. A signal for a folder
    // means new members, or a command that has finished with everything below it.
    refreshFolders([&](const QString &folder) {
        for (QString path = folder; mountFor(path); path = parentOf(path)) {
            if (changed.contains(path) || subtrees.contains(path)) {
                return true;
            }
        }
        return false;
    });
    QSet<QString> parents;
    for (const QString &path : changed) {
        for (QString parent = parentOf(path); mountFor(parent) && !parents.contains(parent); parent = parentOf(parent)) {
            parents.insert(parent);
        }
    }
    for (const QString &parent : std::as_const(parents)) {
        const Entry *entry = find(parent);
        if (entry && entry->asked) {
            stat(parent);
        }
    }
}

}
