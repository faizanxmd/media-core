import AppKit
import SwiftUI

/// Runs `body` now and every `seconds` while the view is shown.
private struct Polling: ViewModifier {
    let seconds: Double
    let token: Int
    let action: () async -> Void

    func body(content: Content) -> some View {
        content.task(id: token) {
            while !Task.isCancelled {
                await action()
                try? await Task.sleep(nanoseconds: UInt64(seconds * 1_000_000_000))
            }
        }
    }
}

extension View {
    func polling(every seconds: Double, token: Int, _ body: @escaping () async -> Void) -> some View {
        modifier(Polling(seconds: seconds, token: token, action: body))
    }
}

/// A rounded group on the admin pages.
struct Card<Content: View>: View {
    let title: String
    var symbol: String?
    @ViewBuilder var content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label {
                Text(title).font(.headline)
            } icon: {
                if let symbol { Image(systemName: symbol).foregroundStyle(Theme.paper) }
            }
            content()
        }
        .padding(18)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(Theme.hairline))
    }
}

// ---- Downloads ----

struct DownloadsView: View {
    @EnvironmentObject private var app: AppModel
    @State private var jobs: [Job]?
    @State private var link = ""
    @State private var adding = false
    @State private var message: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                Card(title: "Add a Download", symbol: "link") {
                    HStack {
                        TextField("Magnet or HTTP link", text: $link)
                            .textFieldStyle(.roundedBorder)
                            .onSubmit(add)
                        Button("Paste") {
                            if let s = NSPasteboard.general.string(forType: .string) { link = s }
                        }
                        Button("Add", action: add)
                            .buttonStyle(.primaryPillSmall)
                            .disabled(link.trimmingCharacters(in: .whitespaces).isEmpty || adding)
                    }
                    Text(message ?? "The server reads the title, year and episode from the link and the files.")
                        .font(.caption).foregroundStyle(Theme.tertiary)
                }
                HStack {
                    Text("Jobs").font(.title3.weight(.semibold))
                    Spacer()
                    Button("Clear Finished") { act { try await $0.clearJobs() } }
                        .disabled(!(jobs ?? []).contains { $0.isFinished })
                }
                if let jobs, jobs.isEmpty {
                    Text("Nothing downloading.").foregroundStyle(Theme.tertiary)
                }
                ForEach(jobs ?? []) { j in JobRow(job: j, act: act) }
            }
            .padding(28)
        }
        .navigationTitle("Downloads")
        .polling(every: 2, token: app.reloadToken) { await load() }
    }

    private func load() async {
        guard let api = app.api else { return }
        do { jobs = try await api.jobs() } catch { app.handle(error) }
    }

    private func add() {
        let url = link.trimmingCharacters(in: .whitespacesAndNewlines).trimmingCharacters(in: CharacterSet(charactersIn: ".,;)"))
        guard !url.isEmpty, let api = app.api else { return }
        adding = true
        Task {
            do {
                try await api.addJob(url: url)
                link = ""
                message = "Added."
                await load()
            } catch { message = error.localizedDescription }
            adding = false
        }
    }

    private func act(_ f: @escaping (APIClient) async throws -> Void) {
        guard let api = app.api else { return }
        Task {
            do { try await f(api) } catch { message = error.localizedDescription }
            await load()
        }
    }
}

struct JobRow: View {
    let job: Job
    let act: (@escaping (APIClient) async throws -> Void) -> Void

    var body: some View {
        HStack(spacing: 14) {
            Image(systemName: icon).font(.title2).foregroundStyle(color).frame(width: 28)
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(job.title?.isEmpty == false ? job.title! : (job.url ?? job.id)).font(.body.weight(.medium)).lineLimit(1)
                    if let s = job.season, s > 0 {
                        Text(job.episode.map { "S\(s) E\($0)" } ?? "S\(s)").font(.caption).foregroundStyle(Theme.tertiary)
                    }
                    Spacer()
                    Text(status).font(.caption.monospacedDigit()).foregroundStyle(Theme.secondary)
                }
                if !job.isFinished { ProgressView(value: job.fraction).tint(Theme.paper) }
                if let e = job.error, !e.isEmpty { Text(e).font(.caption).foregroundStyle(.orange).lineLimit(2) }
            }
            HStack(spacing: 4) {
                if job.isPaused {
                    Button { act { try await $0.job(job.id, "resume") } } label: { Image(systemName: "play.fill") }
                        .help("Resume")
                } else if job.isActive {
                    Button { act { try await $0.job(job.id, "pause") } } label: { Image(systemName: "pause.fill") }
                        .help("Pause")
                }
                if !job.isFinished {
                    Button { act { try await $0.job(job.id, "cancel") } } label: { Image(systemName: "xmark") }
                        .help("Cancel")
                }
            }
            .buttonStyle(.borderless)
        }
        .padding(14)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }

    private var icon: String {
        switch job.state {
        case "done": return "checkmark.circle.fill"
        case "failed": return "exclamationmark.triangle.fill"
        case "cancelled": return "xmark.circle"
        case "paused": return "pause.circle"
        default: return "arrow.down.circle"
        }
    }

    private var color: Color {
        switch job.state {
        case "done": return .green
        case "failed": return .orange
        case "paused": return Color(red: 0.96, green: 0.68, blue: 0.20) // amber
        case "cancelled": return Theme.tertiary
        default: return Theme.paper
        }
    }

    private var status: String {
        var parts = [job.state?.capitalized ?? ""]
        if let t = job.total_bytes, t > 0 {
            parts.append("\(Format.bytes(job.done_bytes ?? 0)) of \(Format.bytes(t))")
        }
        if job.isActive, let s = job.speed_bps, s > 0 {
            parts.append(Format.rate(s))
            if let t = job.total_bytes, t > 0 {
                let left = max(0, t - (job.done_bytes ?? 0)) / s
                parts.append(Format.uptime(left) + " left")
            }
        }
        return parts.joined(separator: " · ")
    }
}

// ---- Devices & pairing ----

struct DevicesView: View {
    @EnvironmentObject private var app: AppModel
    @State private var list: DeviceList?
    @State private var message: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                Card(title: "Waiting to Pair", symbol: "person.badge.clock") {
                    let waiting = list?.waiting ?? []
                    if waiting.isEmpty {
                        Text("A new TV, phone or Mac shows a code here when it asks to pair.")
                            .foregroundStyle(Theme.tertiary)
                    }
                    ForEach(waiting) { w in
                        HStack(spacing: 14) {
                            Image(systemName: kindSymbol(w.kind)).font(.title2).foregroundStyle(Theme.paper).frame(width: 30)
                            VStack(alignment: .leading) {
                                Text(w.name ?? "New device").font(.body.weight(.medium))
                                Text("\(w.code) · \(w.address ?? "")").font(.caption.monospaced()).foregroundStyle(Theme.tertiary)
                            }
                            Spacer()
                            Button("Deny", role: .destructive) { act { try await $0.deny(code: w.code) } }
                                .tint(.red)
                            Menu("Approve") {
                                Button("As Player") { act { try await $0.approve(code: w.code, role: "player") } }
                                Button("As Admin") { act { try await $0.approve(code: w.code, role: "admin") } }
                            } primaryAction: {
                                act { try await $0.approve(code: w.code, role: "player") }
                            }
                            .fixedSize()
                        }
                    }
                }
                Card(title: "Paired Devices", symbol: "checkmark.shield") {
                    ForEach(list?.devices ?? []) { d in
                        HStack(spacing: 14) {
                            Image(systemName: kindSymbol(d.kind)).font(.title2).foregroundStyle(Theme.secondary).frame(width: 30)
                            VStack(alignment: .leading) {
                                HStack {
                                    Text(d.name ?? d.id).font(.body.weight(.medium))
                                    if d.id == app.deviceID {
                                        Text("This Mac").font(.caption2.weight(.bold)).foregroundStyle(Theme.paper)
                                    }
                                }
                                Text(detail(d)).font(.caption).foregroundStyle(Theme.tertiary)
                            }
                            Spacer()
                            if d.id != app.deviceID {
                                Button("Remove", role: .destructive) { act { try await $0.revoke(d.id) } }
                                    .tint(.red)
                            }
                        }
                        .padding(.vertical, 4)
                    }
                }
                if let message { Text(message).foregroundStyle(.orange) }
            }
            .padding(28)
        }
        .navigationTitle("Devices & Pairing")
        .polling(every: 2, token: app.reloadToken) { await load() }
    }

    private func load() async {
        guard let api = app.api else { return }
        do { list = try await api.devices() } catch { app.handle(error) }
    }

    private func act(_ f: @escaping (APIClient) async throws -> Void) {
        guard let api = app.api else { return }
        Task {
            do { try await f(api); message = nil } catch { message = error.localizedDescription }
            await load()
        }
    }

    private func kindSymbol(_ k: String?) -> String {
        switch k {
        case "tv": return "tv"
        case "phone": return "iphone"
        case "macos": return "laptopcomputer"
        case "web": return "globe"
        default: return "terminal"
        }
    }

    private func detail(_ d: Device) -> String {
        var parts = [(d.role ?? "player").capitalized]
        if let s = d.seen, s > 0 {
            let date = Date(timeIntervalSince1970: TimeInterval(s > 10_000_000_000 ? s / 1000 : s))
            parts.append("seen " + date.formatted(.relative(presentation: .named)))
        }
        return parts.joined(separator: " · ")
    }
}

// ---- Server ----

struct ServerView: View {
    @EnvironmentObject private var app: AppModel
    @State private var sys: SystemInfo?
    @State private var playing: [Playing] = []
    @State private var message: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                HStack(alignment: .top, spacing: 20) {
                    Card(title: sys?.name ?? app.serverName, symbol: "server.rack") {
                        stat("Version", sys?.version.map { v in
                            sys?.update?.available == true ? "\(v) (\(sys?.update?.latest ?? "") available)" : v
                        })
                        stat("Up for", sys?.uptime.map(Format.uptime))
                        stat("Library", sys.map { "\($0.movies ?? 0) films · \($0.shows ?? 0) shows" })
                        stat("Library size", sys?.library_bytes.map(Format.bytes))
                        stat("Streams sent", sys?.bytes_out.map(Format.bytes))
                        stat("TMDB", sys?.tmdb_ok == true ? "Connected" : "No key")
                    }
                    Card(title: "Machine", symbol: "cpu") {
                        if let d = sys?.machine?.disk, let t = d.total, t > 0 {
                            meter("Disk", used: t - (d.free ?? 0), total: t)
                        }
                        if let m = sys?.machine?.memory, let t = m.total, t > 0 {
                            meter("Memory", used: t - (m.available ?? 0), total: t)
                        }
                        stat("CPU", sys?.machine?.cpu.map { String(format: "%.0f%%", $0) })
                        stat("Load", sys?.machine?.load.map { String(format: "%.2f on %d cores", $0, sys?.machine?.cpus ?? 0) })
                    }
                }
                Card(title: "Library", symbol: "books.vertical") {
                    HStack {
                        Button { act("Rescanning the library…") { try await $0.rescan() } } label: {
                            Label("Rescan Library", systemImage: "arrow.triangle.2.circlepath")
                        }
                        Button { act("Looking up new titles on TMDB…") { try await $0.tmdbSync() } } label: {
                            Label("TMDB Sync", systemImage: "sparkles")
                        }
                        .disabled(sys?.tmdb_ok != true)
                        Spacer()
                        if let message { Text(message).font(.caption).foregroundStyle(Theme.secondary) }
                    }
                }
                Card(title: "Now Playing", symbol: "play.tv") {
                    if playing.isEmpty { Text("Nothing is playing.").foregroundStyle(Theme.tertiary) }
                    ForEach(playing, id: \.rowID) { p in
                        HStack {
                            VStack(alignment: .leading) {
                                Text(p.show.map { "\($0) · S\(p.season ?? 0) E\(p.episode ?? 0)" } ?? (p.title ?? ""))
                                    .font(.body.weight(.medium))
                                Text(p.device ?? "").font(.caption).foregroundStyle(Theme.tertiary)
                            }
                            Spacer()
                            if let pos = p.pos, let dur = p.dur, dur > 0 {
                                Text("\(Format.clock(ms: pos)) / \(Format.clock(ms: dur))")
                                    .font(.callout.monospacedDigit()).foregroundStyle(Theme.secondary)
                                ProgressView(value: Double(pos), total: Double(dur)).frame(width: 120).tint(Theme.paper)
                            }
                        }
                    }
                }
            }
            .padding(28)
        }
        .navigationTitle("Server")
        .polling(every: 3, token: app.reloadToken) { await load() }
    }

    private func load() async {
        guard let api = app.api else { return }
        do {
            sys = try await api.system()
            playing = (try? await api.playing()) ?? []
        } catch { app.handle(error) }
    }

    private func act(_ note: String, _ f: @escaping (APIClient) async throws -> Void) {
        guard let api = app.api else { return }
        message = note
        Task {
            do { try await f(api); message = "Done." } catch { message = error.localizedDescription }
            app.reloadToken += 1
        }
    }

    @ViewBuilder
    private func stat(_ k: String, _ v: String?) -> some View {
        if let v, !v.isEmpty {
            HStack {
                Text(k).foregroundStyle(Theme.tertiary)
                Spacer()
                Text(v).monospacedDigit()
            }
            .font(.callout)
        }
    }

    private func meter(_ k: String, used: Int64, total: Int64) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(k).foregroundStyle(Theme.tertiary)
                Spacer()
                Text("\(Format.bytes(used)) of \(Format.bytes(total))").monospacedDigit()
            }
            .font(.callout)
            ProgressView(value: Double(used), total: Double(total)).tint(Double(used) / Double(total) > 0.9 ? .orange : Theme.paper)
        }
    }
}
