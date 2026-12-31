/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#pragma once

#include <QJsonObject>
#include <QLocalSocket>
#include <QObject>
#include <QQueue>
#include <QSet>
#include <QTimer>

#include <chrono>
#include <functional>
#include <optional>

namespace Wusel
{

/// One request frame: 4-byte big-endian length, then JSON.
QByteArray encodeRequest(const QString &op, const QString &path);

/// Takes the first complete frame off @p buffer; nothing if it is incomplete.
/// Sets @p broken if the length prefix is beyond what the protocol allows.
std::optional<QByteArray> takeFrame(QByteArray &buffer, bool &broken);

/// An asynchronous connection to one daemon socket. Opens on the first request,
/// sends one request at a time and reconnects with a growing delay.
class Connection : public QObject
{
    Q_OBJECT

public:
    using Reply = std::optional<QJsonObject>; ///< nothing: timeout or connection lost
    using Callback = std::function<void(const Reply &)>;

    Connection(const QString &socketPath, std::chrono::milliseconds timeout, std::chrono::milliseconds backoff, QObject *parent);
    ~Connection() override;

    /// Queues a request and returns at once, without any I/O. A request that is
    /// already queued (but not yet sent) is not queued a second time.
    void request(const QString &op, const QString &path, Callback callback);

Q_SIGNALS:
    void lost(); ///< the daemon is not reachable (any more)
    void restored(); ///< connected again after lost() or a timeout

private:
    struct Request {
        QString key;
        QByteArray frame;
        Callback callback;
    };

    void pump();
    void read();
    void down(bool daemonGone);

    const QString m_socketPath;
    const std::chrono::milliseconds m_minBackoff;
    std::chrono::milliseconds m_backoff;
    QLocalSocket m_socket;
    QByteArray m_buffer;
    QQueue<Request> m_queue;
    QSet<QString> m_queued;
    std::optional<Request> m_inFlight;
    QTimer m_pump;
    QTimer m_timeout;
    QTimer m_reconnect;
    bool m_open = false;
    bool m_interrupted = false;
};

}
