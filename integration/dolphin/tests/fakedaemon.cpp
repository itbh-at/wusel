/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

#include "fakedaemon.h"

#include "connection.h"

#include <QDBusConnection>
#include <QDBusMessage>
#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QLocalSocket>
#include <QtEndian>

using namespace Qt::StringLiterals;

template<typename Function>
void FakeDaemon::inThread(Function function)
{
    QMetaObject::invokeMethod(&m_context, function, Qt::BlockingQueuedConnection);
}

FakeDaemon::FakeDaemon()
{
    if (qEnvironmentVariable("WUSEL_PRIVATE_BUS") != "1"_L1) {
        qFatal("Run the tests through ctest; they need a private bus.");
    }
    qputenv("HOME", QFile::encodeName(home()));
    // Only the stand-in for the command, never a wusel of the user.
    qputenv("PATH", QFile::encodeName(home() + "/.local/bin:/usr/bin:/bin"_L1));
    qputenv("XDG_STATE_HOME", QFile::encodeName(home() + "/state"_L1));
    qputenv("XDG_RUNTIME_DIR", QFile::encodeName(home() + "/run"_L1));
    for (const char *name : {"XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME"}) {
        qunsetenv(name);
    }
    QDir(home()).mkpath(u"run/wusel"_s);
    m_context.moveToThread(&m_thread);
    m_thread.start();
}

FakeDaemon::~FakeDaemon()
{
    stop();
    m_thread.quit();
    m_thread.wait();
}

QString FakeDaemon::home() const
{
    return m_home.path();
}

QString FakeDaemon::root(const QString &account) const
{
    // Not created: nothing under test may need it to exist.
    return home() + "/Wusel"_L1 + (account == "default"_L1 ? QString() : u'-' + account);
}

void FakeDaemon::start(const QString &account)
{
    const QString state = home() + "/state/wusel"_L1 + (account == "default"_L1 ? QString() : "/accounts/"_L1 + account);
    QDir().mkpath(state);
    m_marker = state + "/mountpoint"_L1;
    QFile marker(m_marker);
    if (marker.open(QIODevice::WriteOnly)) {
        marker.write(QFile::encodeName(root(account)));
    }
    inThread([this, account] {
        const QString path = "%1/run/wusel/ipc-%2.sock"_L1.arg(home(), account);
        QLocalServer::removeServer(path);
        m_server = new QLocalServer(&m_context);
        QObject::connect(m_server, &QLocalServer::newConnection, m_server, [this, server = m_server] {
            serve(server->nextPendingConnection()); // m_server may be the one of another account by now
        });
        if (!m_server->listen(path)) {
            qFatal("cannot listen");
        }
    });
}

void FakeDaemon::stop(bool clean)
{
    if (clean && !m_marker.isEmpty()) {
        QFile::remove(m_marker);
    }
    inThread([this] {
        delete std::exchange(m_server, nullptr); // and its connections
    });
}

void FakeDaemon::set(const QString &path, const QJsonObject &fields)
{
    inThread([&] {
        QJsonObject object = fields;
        object["name"_L1] = path.section(u'/', -1);
        m_objects[path] = object;
    });
}

void FakeDaemon::setState(const QString &path, const QString &state)
{
    set(path, state.isEmpty() ? QJsonObject{} : QJsonObject{{u"state"_s, state}});
}

void FakeDaemon::remove(const QString &path)
{
    inThread([&] {
        m_objects.remove(path);
    });
}

void FakeDaemon::setMute(bool mute)
{
    inThread([&] {
        m_mute = mute;
    });
}

void FakeDaemon::setFailing(const QString &op)
{
    inThread([&] {
        m_failing = op;
    });
}

void FakeDaemon::setTooLarge(const QString &folder)
{
    inThread([&] {
        m_tooLarge = folder;
    });
}

void FakeDaemon::setDelay(int milliseconds)
{
    inThread([&] {
        m_delay = milliseconds;
    });
}

void FakeDaemon::setBroken(bool broken)
{
    inThread([&] {
        m_broken = broken;
    });
}

QStringList FakeDaemon::takeRequests()
{
    QStringList requests;
    inThread([&] {
        requests = std::exchange(m_requests, {});
    });
    return requests;
}

static void writeScript(const QString &folder, const QString &name, const QByteArray &text)
{
    QDir().mkpath(folder);
    QFile script(folder + u'/' + name);
    if (!script.open(QIODevice::WriteOnly) || script.write("#!/bin/sh\n" + text + '\n') < 0) {
        qFatal("cannot write a script");
    }
    script.setPermissions(QFile::ReadOwner | QFile::WriteOwner | QFile::ExeOwner);
}

void FakeDaemon::installWusel(const QByteArray &body, const QString &folder) const
{
    // Arguments end with a NUL, calls with another one.
    writeScript(folder.isEmpty() ? home() + "/.local/bin"_L1 : folder, u"wusel"_s, "{ printf '%s\\0' \"$@\"; printf '\\0'; } >>\"$HOME/calls\"\n" + body);
}

static QStringList readList(const QString &name)
{
    QFile file(name);
    QStringList result;
    if (file.open(QIODevice::ReadOnly)) {
        result = QString::fromUtf8(file.readAll()).split(u'\0');
        result.removeLast();
    }
    return result;
}

QList<QStringList> FakeDaemon::calls() const
{
    QList<QStringList> result;
    QStringList call;
    for (const QString &argument : readList(home() + "/calls"_L1)) {
        if (argument.isEmpty()) {
            result.append(std::exchange(call, {}));
        } else {
            call.append(argument);
        }
    }
    return result;
}

void FakeDaemon::emitFileChanged(const QString &absolutePath)
{
    QDBusMessage signal = QDBusMessage::createSignal(u"/at/itbh/Wusel"_s, u"at.itbh.Wusel"_s, u"FileChanged"_s);
    signal << absolutePath;
    QDBusConnection::sessionBus().send(signal);
}

void FakeDaemon::serve(QLocalSocket *socket)
{
    QObject::connect(socket, &QLocalSocket::readyRead, socket, [this, socket, buffer = QByteArray()]() mutable {
        buffer += socket->readAll();
        bool broken = false;
        while (const auto body = Wusel::takeFrame(buffer, broken)) {
            const QJsonObject request = QJsonDocument::fromJson(*body).object();
            const QString op = request.value("op"_L1).toString();
            const QString path = request.value("path"_L1).toString(u"!"_s);
            m_requests.append(op + u' ' + path);
            if (m_mute) {
                continue;
            }
            if (op == "enumerate"_L1 && path == m_tooLarge) {
                socket->abort();
                return;
            }
            QThread::msleep(m_delay);
            const QByteArray json = QJsonDocument(answer(op, path)).toJson(QJsonDocument::Compact);
            QByteArray length(4, Qt::Uninitialized);
            qToBigEndian(m_broken ? 0x7fffffffU : quint32(json.size()), length.data());
            socket->write(length + json);
            if (m_delay > 0) {
                socket->flush();
            }
        }
    });
}

QJsonObject FakeDaemon::answer(const QString &op, const QString &path) const
{
    const QJsonObject notFound{{u"kind"_s, u"error"_s}, {u"ok"_s, false}, {u"error"_s, u"not_found"_s}};
    if (op == m_failing) {
        return {{u"kind"_s, u"error"_s}, {u"ok"_s, false}, {u"error"_s, u"io"_s}};
    }
    if (op == "enumerate"_L1) {
        const QString prefix = path == "/"_L1 ? path : path + u'/';
        QJsonArray entries;
        for (auto it = m_objects.cbegin(); it != m_objects.cend(); ++it) {
            if (it.key().size() > prefix.size() && it.key().startsWith(prefix) && it.key().indexOf(u'/', prefix.size()) < 0) {
                entries.append(it.value());
            }
        }
        return {{u"kind"_s, u"entries"_s}, {u"ok"_s, true}, {u"entries"_s, entries}};
    }
    if (!m_objects.contains(path)) {
        return notFound;
    }
    QJsonObject node = m_objects.value(path);
    node["kind"_L1] = u"node"_s;
    node["ok"_L1] = true;
    return node;
}
