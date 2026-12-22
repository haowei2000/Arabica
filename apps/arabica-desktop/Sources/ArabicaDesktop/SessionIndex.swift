import Foundation

struct DesktopSession: Identifiable, Hashable {
    let id: String
    let cwd: String
    var title: String
    var updatedAt: String?
}

struct ProjectGroup: Identifiable {
    var id: String { path }
    let name: String
    let path: String
    var sessions: [DesktopSession]
}

@MainActor
final class SessionIndex {
    private var cachedProjectGroups: ProjectGroupsCache?

    private struct ProjectGroupsCache {
        let sessionGeneration: UUID
        let projectPaths: [String]
        let hiddenProjectPaths: Set<String>
        let workspacePath: String?
        let groups: [ProjectGroup]
    }

    private static let activityFormatter = ISO8601DateFormatter()
    private static let fractionalActivityFormatter: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return formatter
    }()

    static func activityTimestamp() -> String { activityFormatter.string(from: Date()) }

    private static func activityDate(_ timestamp: String?) -> Date? {
        guard let timestamp else { return nil }
        return fractionalActivityFormatter.date(from: timestamp) ?? activityFormatter.date(from: timestamp)
    }

    static func projectName(for cwd: String) -> String {
        let parts = cwd.split(separator: "/")
        if let wtIndex = parts.firstIndex(of: "worktrees"), wtIndex + 1 < parts.count {
            return String(parts[wtIndex + 1])
        }
        if let pIndex = parts.firstIndex(of: "Projects"), pIndex + 1 < parts.count {
            return String(parts[pIndex + 1])
        }
        let last = URL(fileURLWithPath: cwd).lastPathComponent
        return last.isEmpty ? "Project" : last
    }

    func groups(
        sessions: [DesktopSession], sessionMutationGeneration: UUID, projectPaths: [String],
        hiddenProjectPaths: Set<String>, activePath: String?
    ) -> [ProjectGroup] {
        if let cachedProjectGroups,
            cachedProjectGroups.sessionGeneration == sessionMutationGeneration,
            cachedProjectGroups.projectPaths == projectPaths,
            cachedProjectGroups.hiddenProjectPaths == hiddenProjectPaths,
            cachedProjectGroups.workspacePath == activePath
        {
            return cachedProjectGroups.groups
        }

        // Model updates include every draft edit and streamed chunk. Reuse the sidebar
        // index until its own inputs change, and parse dates outside the sort comparator.
        var map: [String: [(session: DesktopSession, activity: Date)]] = [:]
        for session in sessions {
            let path = URL(fileURLWithPath: session.cwd).standardizedFileURL.path
            guard !hiddenProjectPaths.contains(path) else { continue }
            map[path, default: []].append((session, Self.activityDate(session.updatedAt) ?? .distantPast))
        }
        for path in projectPaths where !hiddenProjectPaths.contains(path) {
            if map[path] == nil { map[path] = [] }
        }
        if let activePath, map[activePath] == nil { map[activePath] = [] }
        var groups = map.map { path, entries in
            ProjectGroup(
                name: Self.projectName(for: path), path: path,
                sessions: entries.sorted { $0.activity > $1.activity }.map(\.session))
        }
        groups.sort { a, b in
            if (a.path == activePath) != (b.path == activePath) { return a.path == activePath }
            let order = a.name.localizedStandardCompare(b.name)
            return order == .orderedSame ? a.path < b.path : order == .orderedAscending
        }
        cachedProjectGroups = ProjectGroupsCache(
            sessionGeneration: sessionMutationGeneration,
            projectPaths: projectPaths,
            hiddenProjectPaths: hiddenProjectPaths,
            workspacePath: activePath,
            groups: groups)
        return groups
    }
}

extension DesktopModel {
    static func projectName(for cwd: String) -> String {
        SessionIndex.projectName(for: cwd)
    }
}
