import Foundation

/// Why the app crashed the last time, for the server's Journal. macOS writes a report of every
/// crash to `~/Library/Logs/DiagnosticReports`; those of this app are sent once the server
/// answers, each one once.
@MainActor
enum CrashReports {
    private static let sentKey = "sentCrashes"
    private static var sending = false

    /// Sends the reports the server hasn't had. They stay where macOS put them.
    static func send(using api: APIClient) {
        guard !sending, let bundle = Bundle.main.bundleIdentifier else { return }
        sending = true
        Task {
            defer { sending = false }
            var sent = UserDefaults.standard.stringArray(forKey: sentKey) ?? []
            let known = Set(sent)
            let found = await Task.detached(priority: .utility) { CrashReport.find(bundle: bundle, known: known) }.value
            for report in found {
                let status = await api.postStatus("/api/v1/crash", report.body)
                guard CrashReport.isOver(status) else { return }
                sent.append(report.id)
                UserDefaults.standard.set(Array(sent.suffix(100)), forKey: sentKey)
            }
        }
    }
}

/// One crash, read from macOS's own report (an `.ips` file: a line of JSON about the report, then
/// the report as JSON).
struct CrashReport: Equatable, Sendable {
    var id: String
    var at: Int
    var version: String
    var system: String
    var message: String
    var detail: String

    /// As much of a stack as the server takes.
    static let longest = 48 << 10
    static let maxAge: TimeInterval = 14 * 24 * 3600

    var body: [String: Any] {
        ["id": id, "at": at, "platform": "mac", "app_version": version, "system": system, "kind": "crash",
         "message": String(message.prefix(300)), "detail": String(detail.prefix(Self.longest))]
    }

    /// The server took it, or never will. Nil: no answer at all.
    static func isOver(_ status: Int?) -> Bool {
        guard let status else { return false }
        return (200..<300).contains(status) || status == 400 || status == 413
    }

    /// The reports about this app that aren't `known`, oldest first, the last few only.
    static func find(bundle: String, known: Set<String>, in folder: URL? = nil) -> [CrashReport] {
        let fm = FileManager.default
        let logs = fm.urls(for: .libraryDirectory, in: .userDomainMask).first?
            .appendingPathComponent("Logs/DiagnosticReports")
        guard let folder = folder ?? logs,
              let files = try? fm.contentsOfDirectory(at: folder, includingPropertiesForKeys: [.contentModificationDateKey])
        else { return [] }
        let recent = files.filter { file in
            guard file.pathExtension == "ips",
                  let changed = try? file.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate
            else { return false }
            return -changed.timeIntervalSinceNow < maxAge
        }
        let reports = recent.compactMap { file -> CrashReport? in
            guard let text = try? String(contentsOf: file, encoding: .utf8) else { return nil }
            return CrashReport(ips: text, bundle: bundle)
        }
        return Array(reports.filter { !known.contains($0.id) }.sorted { $0.at < $1.at }.suffix(10))
    }

    /// Nil when it isn't a crash, or is another app's.
    init?(ips: String, bundle: String) {
        guard let end = ips.firstIndex(of: "\n"),
              let head = Self.object(ips[..<end]),
              head["bundleID"] as? String == bundle, head["bug_type"] as? String == "309",
              let incident = head["incident_id"] as? String,
              let report = Self.object(ips[end...]) else { return nil }
        id = "mac-" + incident
        version = head["app_version"] as? String ?? ""
        at = Self.seconds(report["captureTime"] as? String ?? head["timestamp"] as? String ?? "")
        let os = (report["osVersion"] as? [String: Any])?["train"] as? String
        system = [report["modelCode"] as? String, os].compactMap { $0 }.joined(separator: ", ")

        // what Swift or a framework said before it gave up, which says more than the signal
        let said = (report["asi"] as? [String: [String]] ?? [:]).sorted { $0.key < $1.key }.flatMap(\.value)
        let exception = report["exception"] as? [String: Any] ?? [:]
        let kind = [exception["type"], exception["signal"], exception["subtype"]].compactMap { $0 as? String }
            .joined(separator: " ")
        message = said.first.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) } ?? kind

        let images = (report["usedImages"] as? [[String: Any]] ?? []).map { $0["name"] as? String ?? "?" }
        func stack(_ frames: [[String: Any]]) -> String {
            frames.prefix(80).enumerated().map { n, f in
                let image = (f["imageIndex"] as? Int).flatMap { images.indices.contains($0) ? images[$0] : nil } ?? "?"
                var line = "\(n) \(image) "
                if let symbol = f["symbol"] as? String {
                    line += "\(symbol) + \(f["symbolLocation"] as? Int ?? 0)"
                } else {
                    line += "+\(f["imageOffset"] as? Int ?? 0)"
                }
                if let file = f["sourceFile"] as? String { line += " (\(file):\(f["sourceLine"] as? Int ?? 0))" }
                return line
            }.joined(separator: "\n")
        }
        var parts = [kind] + said
        if let thrown = report["lastExceptionBacktrace"] as? [[String: Any]] {
            parts.append("Thrown at\n" + stack(thrown))
        }
        let threads = report["threads"] as? [[String: Any]] ?? []
        if let n = report["faultingThread"] as? Int, threads.indices.contains(n) {
            let name = threads[n]["name"] as? String ?? threads[n]["queue"] as? String ?? ""
            parts.append("Thread \(n) \(name)\n" + stack(threads[n]["frames"] as? [[String: Any]] ?? []))
        }
        detail = parts.filter { !$0.isEmpty }.joined(separator: "\n")
    }

    private static func object(_ text: Substring) -> [String: Any]? {
        (try? JSONSerialization.jsonObject(with: Data(text.utf8))) as? [String: Any]
    }

    /// "2026-12-30 21:10:05.1234 +0200" in unix seconds; 0 when it says something else.
    private static func seconds(_ time: String) -> Int {
        let whole = time.replacingOccurrences(of: #"\.\d+"#, with: "", options: .regularExpression)
        let format = DateFormatter()
        format.locale = Locale(identifier: "en_US_POSIX")
        format.dateFormat = "yyyy-MM-dd HH:mm:ss Z"
        return format.date(from: whole).map { Int($0.timeIntervalSince1970) } ?? 0
    }
}
