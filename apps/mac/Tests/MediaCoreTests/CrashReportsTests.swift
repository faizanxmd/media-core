import Foundation
import Testing
@testable import MediaCore

struct CrashReportsTests {
    private func ips(bundle: String = "app.example", type: String = "309", incident: String = "AB-1") -> String {
        """
        {"app_name":"Media Core","timestamp":"2026-12-30 21:10:06.00 +0200","app_version":"2.1.2","bug_type":"\(type)","bundleID":"\(bundle)","incident_id":"\(incident)"}
        {
          "captureTime" : "2026-12-30 21:10:05.1234 +0200",
          "modelCode" : "Mac99,1",
          "osVersion" : {"train" : "macOS 15.2"},
          "exception" : {"type" : "EXC_BREAKPOINT", "signal" : "SIGTRAP"},
          "asi" : {"libswiftCore.dylib" : ["Fatal error: Index out of range\\n"]},
          "faultingThread" : 1,
          "threads" : [
            {"frames" : [{"imageOffset" : 1, "imageIndex" : 0, "symbol" : "idle", "symbolLocation" : 4}]},
            {"queue" : "com.apple.main-thread", "frames" : [
              {"imageOffset" : 9, "imageIndex" : 1, "symbol" : "HomeView.body", "symbolLocation" : 12, "sourceFile" : "HomeView.swift", "sourceLine" : 7},
              {"imageOffset" : 16, "imageIndex" : 5}
            ]}
          ],
          "usedImages" : [{"name" : "libsystem"}, {"name" : "Media Core"}]
        }
        """
    }

    @Test func readsWhatMacOSWroteDown() throws {
        let r = try #require(CrashReport(ips: ips(), bundle: "app.example"))
        #expect(r.id == "mac-AB-1")
        #expect(r.at == 1_798_657_805)
        #expect(r.version == "2.1.2")
        #expect(r.system == "Mac99,1, macOS 15.2")
        #expect(r.message == "Fatal error: Index out of range")
        #expect(r.detail.contains("EXC_BREAKPOINT SIGTRAP"))
        #expect(r.detail.contains("Thread 1 com.apple.main-thread\n0 Media Core HomeView.body + 12 (HomeView.swift:7)\n1 ? +16"))
        #expect(!r.detail.contains("idle"))
    }

    @Test func otherAppsAndOtherReportsAreLeftAlone() {
        #expect(CrashReport(ips: ips(bundle: "app.other"), bundle: "app.example") == nil)
        #expect(CrashReport(ips: ips(type: "288"), bundle: "app.example") == nil)
        #expect(CrashReport(ips: "not a report", bundle: "app.example") == nil)
    }

    @Test func findsOnlyWhatTheServerHasNotHad() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("crashes-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        for n in ["A", "B"] {
            try ips(incident: n).write(to: dir.appendingPathComponent("\(n).ips"), atomically: true, encoding: .utf8)
        }
        try "x".write(to: dir.appendingPathComponent("c.txt"), atomically: true, encoding: .utf8)
        let found = CrashReport.find(bundle: "app.example", known: ["mac-A"], in: dir)
        #expect(found.map(\.id) == ["mac-B"])
    }

    @Test func aReportWaitsUntilTheServerSettlesIt() {
        #expect(CrashReport.isOver(200) && CrashReport.isOver(400))
        #expect(!CrashReport.isOver(nil) && !CrashReport.isOver(401) && !CrashReport.isOver(404) && !CrashReport.isOver(503))
    }
}
