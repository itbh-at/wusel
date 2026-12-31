/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "connection.h"

#include <QJsonDocument>
#include <QtEndian>

using namespace Qt::StringLiterals;
using namespace std::chrono_literals;

namespace Wusel
{

constexpr quint32 MaxFrame = 8 * 1024 * 1024;
constexpr auto MaxBackoff = 30s;

QByteArray encodeRequest(const QString &op, const QString &path)
{
    const QByteArray body = QJsonDocument(QJsonObject{{u"op"_s, op}, {u"path"_s, path}}).toJson(QJsonDocument::Compact);
    QByteArray frame(4, Qt::Uninitialized);
    qToBigEndian(quint32(body.size()), frame.data());
    return frame + body;
}

std::optional<QByteArray> takeFrame(QByteArray &buffer, bool &broken)
{
    if (buffer.size() < 4) {
        return std::nullopt;
    }
    const auto length = qFromBigEndian<quint32>(buffer.constData());
    broken = length == 0 || length > MaxFrame;
    if (broken || buffer.size() - 4 < qsizetype(length)) {
        return std::nullopt;
    }
    const QByteArray body = buffer.sliced(4, length);
    buffer.remove(0, 4 + qsizetype(length));
    return body;
}

Connection::Connection(const QString &socketPath, std::chrono::milliseconds timeout, std::chrono::milliseconds backoff, QObject *parent)
    : QObject(parent)
    , m_socketPath(socketPath)
    , m_minBackoff(backoff)
    , m_backoff(backoff)
{
    m_pump.setSingleShot(true);
    m_timeout.setSingleShot(true);
    m_timeout.setInterval(timeout);
    m_reconnect.setSingleShot(true);
    connect(&m_pump, &QTimer::timeout, this, &Connection::pump);
    connect(&m_reconnect, &QTimer::timeout, this, &Connection::pump);
    // The stream cannot be resynchronised after a missing answer.
    connect(&m_timeout, &QTimer::timeout, this, [this] {
        down(false);
    });
    connect(&m_socket, &QLocalSocket::connected, this, [this] {
        m_pump.start();
        if (std::exchange(m_interrupted, false)) {
            Q_EMIT restored();
        }
    });
    connect(&m_socket, &QLocalSocket::readyRead, this, &Connection::read);
    connect(&m_socket, &QLocalSocket::errorOccurred, this, [this] {
        down(true);
    });
    connect(&m_socket, &QLocalSocket::disconnected, this, [this] {
        down(true);
    });
}

Connection::~Connection()
{
    // Closing reports a disconnect, by which time the timers would be gone.
    m_socket.disconnect(this);
}

void Connection::request(const QString &op, const QString &path, Callback callback)
{
    const QString key = op + u' ' + path;
    if (m_queued.contains(key)) {
        return;
    }
    m_queued.insert(key);
    m_queue.enqueue({key, encodeRequest(op, path), std::move(callback)});
    // Through the event loop: connecting reports failures synchronously, and
    // the caller may be inside a view's paint path.
    m_pump.start();
}

void Connection::pump()
{
    if (!m_open) {
        if (!m_reconnect.isActive()) {
            m_open = true;
            m_socket.connectToServer(m_socketPath);
        }
        return;
    }
    if (m_socket.state() != QLocalSocket::ConnectedState || m_inFlight || m_queue.isEmpty()) {
        return;
    }
    m_inFlight = m_queue.dequeue();
    m_queued.remove(m_inFlight->key);
    m_timeout.start();
    m_socket.write(m_inFlight->frame);
}

void Connection::read()
{
    m_buffer += m_socket.readAll();
    bool broken = false;
    while (const auto body = takeFrame(m_buffer, broken)) {
        const QJsonDocument json = QJsonDocument::fromJson(*body);
        if (!m_inFlight || !json.isObject()) {
            broken = true;
            break;
        }
        m_timeout.stop();
        m_backoff = m_minBackoff;
        const Request done = *std::exchange(m_inFlight, std::nullopt);
        done.callback(json.object());
        m_pump.start();
    }
    if (broken) {
        down(true);
    }
}

void Connection::down(bool daemonGone)
{
    if (!m_open) {
        return; // the abort() below reports itself through the same signals
    }
    m_open = false;
    m_socket.abort();
    m_buffer.clear();
    m_timeout.stop();
    m_reconnect.start(m_backoff);
    m_backoff = std::min<std::chrono::milliseconds>(m_backoff * 2, MaxBackoff);
    if (const auto failed = std::exchange(m_inFlight, std::nullopt)) {
        failed->callback(std::nullopt);
    }
    // After a timeout as well: a restart during the pause would go unnoticed.
    m_interrupted = true;
    if (daemonGone) {
        Q_EMIT lost();
    }
}

}
