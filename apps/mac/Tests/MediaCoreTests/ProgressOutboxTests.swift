import Foundation
import Testing
@testable import MediaCore

@MainActor
struct ProgressOutboxTests {
    private func tempFile() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("progress-outbox-\(UUID().uuidString)/outbox.json")
    }

    private func report(server: String = "http://10.0.0.2:8790", profile: String = "kids", id: String = "film",
                        ended: Bool = true, session: String = "s1", seq: Int64 = 5, at: Double = 1_000) -> PendingProgress {
        PendingProgress(server: server, profile: profile, id: id, pos: ended ? 6_000_000 : 3_000_000, dur: 6_000_000,
                        ended: ended, session: session, seq: seq, at: at)
    }

    @Test func closingAPausedWindowDoesNotCreateNewActivity() {
        let pause = report(ended: false)
        #expect(pause.matchesStop(id: "film", position: pause.pos + 150, ended: false))
        #expect(!pause.matchesStop(id: "film", position: pause.pos - 30_000, ended: false))
        #expect(!pause.matchesStop(id: "next", position: pause.pos, ended: false))
        #expect(!pause.matchesStop(id: "film", position: pause.pos, ended: true))
    }

    @Test func statusDecidesRetry() {
        #expect(ProgressSendResult.from(status: 200) == .done)
        #expect(ProgressSendResult.from(status: nil) == .retry)
        #expect(ProgressSendResult.from(status: 503) == .retry)
        #expect(ProgressSendResult.from(status: 401) == .retry)
        #expect(ProgressSendResult.from(status: 404) == .drop)
        #expect(ProgressSendResult.from(status: 409) == .drop)
        #expect(ProgressSendResult.from(status: 400) == .drop)
    }

    @Test func firstSendIncludesPlaybackTime() {
        let p = report()
        #expect(p.body["session"] as? String == "s1")
        #expect(p.body["seq"] as? Int64 == 5)
        #expect(p.body["at"] as? Double == 1_000)
    }

    @Test func failedCompletionSurvivesReopenAndRetriesWithOriginalOrder() async {
        let file = tempFile()
        let first = ProgressOutbox(file: file, now: { Date(timeIntervalSince1970: 2_000) })
        first.add(report())
        await first.flush(server: "http://10.0.0.2:8790") { _ in .retry }
        #expect(first.pending.count == 1)

        // The app quits and opens again.
        let reopened = ProgressOutbox(file: file, now: { Date(timeIntervalSince1970: 3_000) })
        #expect(reopened.pending.count == 1)
        var sent: [PendingProgress] = []
        await reopened.flush(server: "http://10.0.0.2:8790") { p in sent.append(p); return .done }
        #expect(sent.count == 1)
        #expect(sent.first?.profile == "kids")
        #expect(sent.first?.ended == true)
        #expect(sent.first?.body["at"] as? Double == 1_000)
        #expect(sent.first?.body["seq"] as? Int64 == 5)
        #expect(reopened.pending.isEmpty)
        #expect(!FileManager.default.fileExists(atPath: file.path))
    }

    @Test func onlyTheOriginalServerGetsIt() async {
        let box = ProgressOutbox(file: tempFile())
        box.add(report(server: "http://10.0.0.2:8790"))
        var sent = 0
        await box.flush(server: "http://10.0.0.3:8790") { _ in sent += 1; return .done }
        #expect(sent == 0)
        #expect(box.hasPending(server: "http://10.0.0.2:8790"))
    }

    @Test func permanentRefusalIsDropped() async {
        let box = ProgressOutbox(file: tempFile())
        box.add(report())
        await box.flush(server: "http://10.0.0.2:8790") { _ in .drop }
        #expect(box.pending.isEmpty)
    }

    @Test func laterReportOfSameSessionReplacesEarlierButNeverACompletion() {
        let box = ProgressOutbox(file: tempFile())
        box.add(report(ended: false, seq: 3))
        box.add(report(ended: true, seq: 4))
        #expect(box.pending.map(\.seq) == [4])
        box.add(report(ended: false, seq: 6))
        #expect(box.pending.map(\.seq) == [4, 6])
        // Another profile or session is its own report.
        box.add(report(profile: "default", seq: 7))
        box.add(report(session: "s2", seq: 1))
        #expect(box.pending.count == 4)
    }

    @Test func oldReportsExpireOnLoad() {
        let file = tempFile()
        ProgressOutbox(file: file).add(report(at: 1_000))
        let later = ProgressOutbox(file: file, now: { Date(timeIntervalSince1970: 1_000 + ProgressOutbox.maxAge + 1) })
        #expect(later.pending.isEmpty)
    }

    @Test func sendsOldestFirst() async {
        let box = ProgressOutbox(file: tempFile())
        box.add(report(id: "b", session: "s2", at: 2_000))
        box.add(report(id: "a", session: "s1", at: 1_000))
        var order: [String] = []
        await box.flush(server: "http://10.0.0.2:8790") { p in order.append(p.id); return .done }
        #expect(order == ["a", "b"])
    }
}
