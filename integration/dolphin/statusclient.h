/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#pragma once

#include "mounts.h"

#include <QDeadlineTimer>
#include <QElapsedTimer>
#include <QHash>
#include <QJsonObject>
#include <QObject>
#include <QSet>
#include <QStringList>
#include <QTimer>

#include <chrono>
#include <functional>
#include <optional>
#include <unordered_map>

namespace Wusel
{

class Connection;

/// What a file manager draws for one file or folder.
struct Status {
    QString emblem; ///< one of the known states, or empty for "no emblem"
    bool group = false; ///< root of a Team/Group folder
    bool operator==(const Status &) const = default;
};

/// Reads the status fields of a `stat` reply or an `enumerate` entry. Unknown
/// values yield no emblem.
Status parseStatus(const QJsonObject &object);

struct Timing {
    std::chrono::milliseconds coalesce{150}; ///< FileChanged to re-query
    std::chrono::milliseconds slow{1000}; ///< FileChanged to parents and listings
    std::chrono::milliseconds timeout{15000}; ///< per request
    std::chrono::milliseconds backoff{250}; ///< first reconnect delay
    std::chrono::milliseconds retry{5000}; ///< first repetition of a failed request
    std::chrono::milliseconds rescan{5000}; ///< at most one marker scan per this
};

/// Cached file status of all mounts of this user. Single-threaded and never
/// blocking: a lookup answers from memory, everything else runs in the event loop.
class StatusClient : public QObject
{
    Q_OBJECT

public:
    explicit StatusClient(const Timing &timing = {}, QObject *parent = nullptr);

    /// The cached status, or nothing if it is unknown. If @p path lies in a
    /// mount the status is then requested, and statusChanged() follows unless
    /// there turns out to be nothing to draw.
    std::optional<Status> lookup(const QString &path);

Q_SIGNALS:
    /// Emitted after the cache was updated, only for paths that were looked up
    /// and only if the status differs from the previous answer.
    void statusChanged(const QString &path, const Wusel::Status &status);

private Q_SLOTS:
    void onFileChanged(const QString &path);

private:
    struct Entry {
        Status status{};
        bool known = false;
        bool asked = false; ///< a view wants to know, not just listed along
        bool missing = false; ///< the daemon does not know it (any more)
    };
    struct Folder {
        QHash<QString, Entry> entries;
        quint64 lastUsed = 0; ///< 0: never looked at
        bool loaded = false;
        bool loading = false; ///< requested, or waiting for another try
        int failures = 0;
        int notFound = 0; ///< how many of the last failures said so
        int unanswered = 0; ///< how many of the last listings got no answer at all
        bool unlistable = false; ///< too large for one answer: ask for each entry
        QDeadlineTimer retryAt{QDeadlineTimer::Forever};
        QDeadlineTimer justFailed;
    };
    struct FailedStat {
        int failures = 0;
        int notFound = 0; ///< how many of the last failures said so
        QDeadlineTimer retryAt{QDeadlineTimer::Forever};
    };
    struct Served {
        Mount mount;
        Connection *connection;
    };
    const Served *mountFor(const QString &path) const;
    Entry *find(const QString &path);
    void trim(const QString &keep);
    void drop(const QString &folder);
    void notify(const QStringList &paths);

    void scan();
    void forget(const QString &root);
    void onLost(Connection *connection);
    void onRestored(Connection *connection);

    void load(const QString &folder);
    void onListing(const QString &folder, const std::optional<QJsonObject> &reply);
    void stat(const QString &path);
    void onStat(const QString &path, const std::optional<QJsonObject> &reply);
    void repeatStat(const QString &path, bool notFound);
    void retryIn(std::chrono::milliseconds delay);
    void retry();
    bool isWanted(const QString &path);
    void refreshFolders(const std::function<bool(const QString &)> &matches);

    void change(const QString &path);
    void flushChanged();
    void flushSlow();
    const Timing m_timing;
    QList<Served> m_mounts;
    std::unordered_map<QString, Folder> m_folders; // references stay valid on insert
    quint64 m_clock = 0;

    QHash<QString, FailedStat> m_failed;
    QSet<QString> m_changed;
    QSet<QString> m_slow; // named by a signal
    QSet<QString> m_subtrees; // folders seen to have been pinned or unpinned
    QStringList m_unmatched; // looked up outside every known mount
    QElapsedTimer m_lastScan;

    QTimer m_retryTimer;
    QTimer m_changedTimer;
    QTimer m_slowTimer;
    QTimer m_scanTimer;
};

}
