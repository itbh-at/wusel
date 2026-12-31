/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#pragma once

#include <QJsonObject>
#include <QLocalServer>
#include <QMap>
#include <QStringList>
#include <QTemporaryDir>
#include <QThread>

/// Stands in for the environment of a user running Wusel: a temporary home with
/// marker files, and a daemon speaking the wire protocol from its own thread, so
/// that clients which block on it can be tested as well.
class FakeDaemon
{
public:
    /// Points HOME and all XDG directories into a temporary directory. Aborts
    /// unless the test runs on a private bus.
    FakeDaemon();
    ~FakeDaemon();

    QString home() const;
    QString root(const QString &account = QStringLiteral("default")) const;

    void start(const QString &account = QStringLiteral("default"));
    /// Closes the socket and all connections; a clean exit removes the marker.
    void stop(bool clean = true);

    /// Adds or replaces an object; @p path is relative to the root, "/a/b".
    void set(const QString &path, const QJsonObject &fields);
    void setState(const QString &path, const QString &state);
    void remove(const QString &path);

    /// Accept requests but never answer them.
    void setMute(bool mute);
    /// Answer this operation with an error; none if empty.
    void setFailing(const QString &op);
    /// Hang up instead of listing this folder; none if empty.
    void setTooLarge(const QString &folder);
    /// Take this long for every answer.
    void setDelay(int milliseconds);
    /// Announce frames of an impossible length.
    void setBroken(bool broken);

    /// The requests since the last call, as "op path". Requests without a path
    /// are recorded as "op !".
    QStringList takeRequests();

    /// Installs a wusel that writes its arguments down and then runs @p body, a
    /// piece of shell script.
    void installWusel(const QByteArray &body = {}, const QString &folder = {}) const;
    /// The arguments of every wusel started so far.
    QList<QStringList> calls() const;
    static void emitFileChanged(const QString &absolutePath);

private:
    void serve(QLocalSocket *socket);
    QJsonObject answer(const QString &op, const QString &path) const;
    template<typename Function>
    void inThread(Function function);

    QTemporaryDir m_home;
    QThread m_thread;
    QObject m_context;
    QLocalServer *m_server = nullptr;
    QString m_marker;
    QMap<QString, QJsonObject> m_objects;
    QStringList m_requests;
    QString m_failing;
    QString m_tooLarge;
    int m_delay = 0;
    bool m_mute = false;
    bool m_broken = false;
};
