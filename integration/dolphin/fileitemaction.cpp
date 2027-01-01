/*
 * SPDX-License-Identifier: Apache-2.0
 * Copyright 2026 IT Beratung Hermann GmbH and contributors
 */

// The "Wusel" submenu in Dolphin's context menu. It offers what the Nautilus
// extension offers, by the same rules, and like there every action is a run of
// the `wusel` command.

#include "connection.h"
#include "mounts.h"

#include <KAbstractFileItemActionPlugin>
#include <KFileItemListProperties>
#include <KLocalizedString>
#include <KPluginFactory>

#include <QAction>
#include <QClipboard>
#include <QDeadlineTimer>
#include <QDesktopServices>
#include <QDir>
#include <QFile>
#include <QGuiApplication>
#include <QJsonDocument>
#include <QMenu>
#include <QPointer>
#include <QProcess>
#include <QStandardPaths>
#include <QTemporaryFile>
#include <QTimer>
#include <QUrl>

#include <functional>

using namespace Qt::StringLiterals;
using namespace std::chrono_literals;

// KIO wants the entries at once, so the menu has to wait for the daemon. This is
// the limit for all selected files together, not for each.
constexpr auto StatLimit = 100ms;
// Requests sent ahead of their answers.
constexpr qsizetype StatWindow = 32;
// "wusel pin" records the pin before it downloads, but announces it at the end.
constexpr auto EarlyLook = 500ms;

namespace
{

struct Item {
    QString path;
    std::optional<QJsonObject> reply; ///< nothing: no answer in time
};

/// Asks for all items over a connection of its own, without running the event
/// loop. Returns false if no daemon is listening.
bool queryItems(const Wusel::Mount &mount, QList<Item> &items, const QDeadlineTimer &deadline)
{
    QLocalSocket socket;
    socket.connectToServer(mount.socket);
    if (!socket.waitForConnected(int(deadline.remainingTime()))) {
        return false;
    }
    qsizetype sent = 0;
    QByteArray buffer;
    bool broken = false;
    for (qsizetype i = 0; i < items.size() && !deadline.hasExpired();) {
        for (; sent < std::min(items.size(), i + StatWindow); ++sent) {
            socket.write(Wusel::encodeRequest(u"stat"_s, *Wusel::relativePath(mount.root, items.at(sent).path)));
        }
        if (const auto body = Wusel::takeFrame(buffer, broken)) {
            items[i++].reply = QJsonDocument::fromJson(*body).object();
        } else if (broken || !socket.waitForReadyRead(int(deadline.remainingTime()))) {
            break;
        } else {
            buffer += socket.readAll();
        }
    }
    return true;
}

/// The same places as in the Nautilus extension: the PATH of a file manager is
/// not always that of the user's shell.
QString findWusel()
{
    const QString found = QStandardPaths::findExecutable(u"wusel"_s);
    return found.isEmpty() ? QStandardPaths::findExecutable(u"wusel"_s, {u"/usr/local/bin"_s, u"/usr/bin"_s, QDir::homePath() + "/.local/bin"_L1}) : found;
}

}

class WuselFileItemAction : public KAbstractFileItemActionPlugin
{
    Q_OBJECT

public:
    using KAbstractFileItemActionPlugin::KAbstractFileItemActionPlugin;

    QList<QAction *> actions(const KFileItemListProperties &properties, QWidget *parentWidget) override;

private:
    void run(const QString &verb, const QStringList &paths, const QString &failure);
    void withWebUrl(const QStringList &arguments, const std::function<void(const QString &)> &use);
};

QList<QAction *> WuselFileItemAction::actions(const KFileItemListProperties &properties, QWidget *parentWidget)
{
    // An action is offered if it applies to anything selected, and runs for what
    // it applies to. What did not answer in time has no known state, so it gets
    // none of the actions that depend on one; an entry says that it is missing.
    bool ours = false, canPin = false, unanswered = false;
    QStringList pin, unpin, update;
    const QList<QUrl> urls = properties.urlList();
    const QList<Wusel::Mount> mounts = Wusel::discoverMounts();
    const QDeadlineTimer deadline(StatLimit);
    for (const Wusel::Mount &mount : mounts) {
        QList<Item> items;
        for (const QUrl &url : urls) {
            const QString path = url.isLocalFile() ? QDir::cleanPath(url.toLocalFile()) : QString();
            if (Wusel::relativePath(mount.root, path)) {
                items.append({path, {}});
            }
        }
        if (items.isEmpty() || !queryItems(mount, items, deadline)) {
            continue;
        }
        for (const Item &item : std::as_const(items)) {
            const bool isRoot = item.path == mount.root; // "wusel pin" refuses that
            if (!item.reply) {
                ours = unanswered = true;
                continue;
            }
            if (item.reply->value("kind"_L1) != "node"_L1) {
                continue; // not known to the daemon
            }
            ours = true;
            const QString state = item.reply->value("state"_L1).toString();
            const bool outdated = state == "pinned-pending"_L1 || state == "pinned-stale"_L1;
            if (outdated) {
                update.append(item.path);
            }
            if (outdated || state == "pinned"_L1) {
                unpin.append(item.path);
            } else if (!isRoot) {
                pin.append(item.path);
                // A folder that is not pinned has no state.
                canPin = canPin || state.isEmpty() || state == "online-only"_L1 || state == "cached"_L1;
            }
        }
    }
    const bool single = urls.size() == 1;
    if (!ours || (!single && !canPin && unpin.isEmpty() && !unanswered)) {
        return {};
    }

    auto *menu = new QMenu(parentWidget);
    const auto add = [&](const QString &icon, const QString &text, const std::function<void()> &trigger) {
        connect(menu->addAction(QIcon::fromTheme(icon), text), &QAction::triggered, this, trigger);
    };
    if (unanswered) {
        menu->addAction(i18nc("@item:inmenu disabled, the daemon has not answered in time", "Status not available yet"))->setEnabled(false);
    }
    if (!update.isEmpty()) {
        add(u"view-refresh"_s, i18nc("@action:inmenu fetch the current version", "Update Now"), [this, update] {
            run(u"update"_s, update, i18nc("@info", "Not everything could be updated."));
        });
    }
    if (canPin) {
        add(u"wusel-dolphin-pinned"_s, i18nc("@action:inmenu", "Make Available Offline"), [this, pin] {
            run(u"pin"_s, pin, i18nc("@info", "Not everything could be made available offline."));
        });
    }
    if (!unpin.isEmpty()) {
        add(u"wusel-dolphin-online-only"_s, i18nc("@action:inmenu", "Stop Keeping Offline"), [this, unpin] {
            run(u"unpin"_s, unpin, i18nc("@info", "Not everything could be released from being kept offline."));
        });
    }
    if (single) {
        const QString path = QDir::cleanPath(urls.constFirst().toLocalFile());
        const auto open = [](const QString &url) {
            QDesktopServices::openUrl(QUrl(url));
        };
        add(u"internet-services"_s, i18nc("@action:inmenu", "Open in Nextcloud"), [this, path, open] {
            withWebUrl({path}, open);
        });
        if (!properties.isDirectory()) {
            add(u"folder-cloud"_s, i18nc("@action:inmenu the folder that contains the file", "Open Folder in Nextcloud"), [this, path, open] {
                withWebUrl({u"--reveal"_s, path}, open);
            });
        }
        add(u"edit-copy"_s, i18nc("@action:inmenu", "Copy Internal Link"), [this, path] {
            withWebUrl({path}, [](const QString &url) {
                QGuiApplication::clipboard()->setText(url);
            });
        });
    }

    auto *entry = new QAction(QIcon::fromTheme(u"at.itbh.Wusel"_s, QIcon::fromTheme(u"folder-cloud"_s)), u"Wusel"_s, parentWidget);
    entry->setMenu(menu);
    connect(entry, &QObject::destroyed, menu, &QObject::deleteLater);
    return {entry};
}

/// Runs "wusel VERB PATH" for each path, one after the other. The command finds
/// the account by the path.
void WuselFileItemAction::run(const QString &verb, const QStringList &paths, const QString &failure)
{
    const QString program = findWusel();
    if (program.isEmpty()) {
        Q_EMIT error(i18nc("@info", "The program “wusel” was not found."));
        return;
    }
    // Through a file, as there may be more names than fit into arguments. The
    // new process has it open by the time it is removed here.
    QTemporaryFile names;
    bool written = names.open();
    for (const QString &path : paths) {
        written = written && names.write(QFile::encodeName(path) + '\0') > 0;
    }
    if (!written || !names.flush()) {
        Q_EMIT error(failure);
        return;
    }

    const auto announce = [paths] {
        for (const QString &path : paths) {
            Wusel::announceChange(path);
        }
    };
    // Without a parent: the destructor would end the command, which has to
    // outlive the menu and also the file manager.
    auto *process = new QProcess;
    const auto finish = [process, announce, failure, plugin = QPointer(this)](bool ok) {
        if (!ok) {
            announce(); // the command does so only when it succeeds
            if (plugin) {
                Q_EMIT plugin->error(failure);
            }
        }
        process->deleteLater();
    };
    connect(process, &QProcess::finished, process, [finish](int code, QProcess::ExitStatus status) {
        finish(status == QProcess::NormalExit && code == 0);
    });
    connect(process, &QProcess::errorOccurred, process, [finish](QProcess::ProcessError error) {
        if (error == QProcess::FailedToStart) {
            finish(false);
        }
    });
    QTimer::singleShot(EarlyLook, process, announce);
    process->setStandardInputFile(names.fileName());
    process->setStandardOutputFile(QProcess::nullDevice());
    process->setProcessChannelMode(QProcess::ForwardedErrorChannel);
    process->setWorkingDirectory(u"/"_s);
    process->start(u"xargs"_s, {u"-0"_s, u"-r"_s, u"-n"_s, u"1"_s, program, verb});
}

/// Passes on the link that "wusel web url" prints. That may take a while: the
/// command reads the credentials, and the keyring may ask for its password.
void WuselFileItemAction::withWebUrl(const QStringList &arguments, const std::function<void(const QString &)> &use)
{
    const QString program = findWusel();
    if (program.isEmpty()) {
        Q_EMIT error(i18nc("@info", "The program “wusel” was not found."));
        return;
    }
    auto *process = new QProcess(this);
    const auto finish = [this, process, use](bool ok) {
        const QString url = ok ? QString::fromUtf8(process->readAllStandardOutput()).trimmed() : QString();
        process->deleteLater();
        if (url.startsWith("https://"_L1) || url.startsWith("http://"_L1)) {
            use(url);
        } else {
            Q_EMIT error(i18nc("@info", "Wusel could not provide a link."));
        }
    };
    connect(process, &QProcess::finished, this, [finish](int code, QProcess::ExitStatus status) {
        finish(status == QProcess::NormalExit && code == 0);
    });
    connect(process, &QProcess::errorOccurred, this, [finish](QProcess::ProcessError error) {
        if (error == QProcess::FailedToStart) {
            finish(false);
        }
    });
    process->setStandardInputFile(QProcess::nullDevice());
    process->setWorkingDirectory(u"/"_s);
    process->start(program, QStringList{u"web"_s, u"url"_s} + arguments);
}

K_PLUGIN_CLASS_WITH_JSON(WuselFileItemAction, "wuselfileitemaction.json")

#include "fileitemaction.moc"
