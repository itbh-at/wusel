// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 IT Beratung Hermann GmbH and contributors

import Foundation

/// The set of container paths the user has actually opened (Finder called
/// `enumerateItems` on them).
///
/// It lives in the shared WuselKit sources (compiled into both targets), not the
/// extension alone, because both processes read it: the **extension** records
/// opens and reports live changes only for these folders; the **agent** reads
/// the same file in the App Group container. The agent clears it on a domain
/// reset, matching Finder's freshly-emptied replica.
enum KnownContainers {
    static let filename = "known-containers"
    private static let lock = NSLock()

    private static var url: URL? {
        SharedPaths.containerURL?.appendingPathComponent(filename)
    }

    static func remember(_ path: String) {
        guard path.hasPrefix("/"), let url = url else { return }
        lock.lock()
        defer { lock.unlock() }
        var set = read(url)
        guard set.insert(path).inserted else { return }
        try? Data((set.joined(separator: "\n") + "\n").utf8).write(to: url)
    }

    static func snapshot() -> Set<String> {
        guard let url = url else { return [] }
        lock.lock()
        defer { lock.unlock() }
        return read(url)
    }

    private static func read(_ url: URL) -> Set<String> {
        guard let data = try? Data(contentsOf: url),
            let text = String(data: data, encoding: .utf8)
        else { return [] }
        return Set(text.split(separator: "\n").map(String.init))
    }
}
