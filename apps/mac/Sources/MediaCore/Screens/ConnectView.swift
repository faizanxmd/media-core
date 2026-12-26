import SwiftUI

/// No server yet: the ones found on the network, or an address typed in.
struct ConnectView: View {
    @EnvironmentObject private var app: AppModel
    let message: String?
    @State private var found: [FoundServer] = []
    @State private var searching = false
    @State private var address = ""
    @State private var busy = false
    @State private var failed: String?

    var body: some View {
        VStack(spacing: 28) {
            VStack(spacing: 14) {
                DiscMark(size: 84)
                Text("Connect to Media Core").font(.largeTitle.weight(.semibold))
                Text(failed ?? message ?? "Pick the server on your home network, or type its address.")
                    .foregroundStyle(Theme.secondary)
                    .multilineTextAlignment(.center)
            }
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text("On this network").font(.headline)
                    Spacer()
                    if searching { ProgressView().controlSize(.small) }
                    Button { Task { await search() } } label: { Label("Search Again", systemImage: "arrow.clockwise") }
                        .buttonStyle(.borderless)
                        .disabled(searching)
                }
                if found.isEmpty && !searching {
                    Text("No server answered.").foregroundStyle(Theme.tertiary).padding(.vertical, 6)
                }
                ForEach(found) { s in
                    Button { connect(s.addresses) } label: {
                        HStack(spacing: 12) {
                            Image(systemName: "server.rack").font(.title3).foregroundStyle(Theme.paper)
                            VStack(alignment: .leading) {
                                Text(s.name).font(.body.weight(.medium))
                                Text(s.addresses.first ?? "").font(.caption.monospaced()).foregroundStyle(Theme.tertiary)
                            }
                            Spacer()
                            Image(systemName: "chevron.right").foregroundStyle(Theme.tertiary)
                        }
                        .padding(12)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                }
                Divider().padding(.vertical, 6)
                Text("Address").font(.headline)
                HStack {
                    TextField("10.0.0.2", text: $address)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit { connect([address]) }
                    Button("Connect") { connect([address]) }
                        .buttonStyle(.primaryPillSmall)
                        .keyboardShortcut(.defaultAction)
                        .disabled(address.trimmingCharacters(in: .whitespaces).isEmpty || busy)
                }
            }
            .frame(width: 420)
            .padding(22)
            .glassPanel(cornerRadius: 18)
            if busy { ProgressView() }
        }
        .padding(40)
        .task { await search() }
    }

    private func search() async {
        searching = true
        found = await Discovery.run()
        searching = false
    }

    private func connect(_ addresses: [String]) {
        busy = true
        failed = nil
        Task {
            for a in addresses where !a.isEmpty {
                if await app.use(a) { busy = false; return }
            }
            busy = false
            failed = "Nothing answered at \(addresses.first ?? "that address"). Is the server running?"
        }
    }
}

/// A code to approve on the server.
struct PairingView: View {
    @EnvironmentObject private var app: AppModel
    let code: String
    let url: String?

    var body: some View {
        VStack(spacing: 26) {
            DiscMark(size: 72)
            VStack(spacing: 8) {
                Text("Pair This Mac").font(.largeTitle.weight(.semibold))
                Text("Approve this code on \(app.serverName)'s website, under Devices.")
                    .foregroundStyle(Theme.secondary)
            }
            Text(code)
                .font(.system(size: 54, weight: .semibold, design: .monospaced))
                .tracking(6)
                .padding(.horizontal, 36)
                .padding(.vertical, 18)
                .glassPanel(cornerRadius: 20)
                .textSelection(.enabled)
            HStack(spacing: 10) {
                ProgressView().controlSize(.small)
                Text("Waiting for approval…").foregroundStyle(Theme.tertiary)
            }
            HStack {
                if let url, let u = URL(string: url) {
                    Link("Open the Approval Page", destination: u)
                }
                Button("Use Another Server") { app.forget() }
            }
        }
        .padding(40)
    }
}
