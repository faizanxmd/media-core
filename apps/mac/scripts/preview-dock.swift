#!/usr/bin/env swift
// Run with "swift apps/mac/scripts/preview-dock.swift" from the checkout.
// Only this process's Dock tile changes. No install, settings or server required.
import AppKit

let directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
    .deletingLastPathComponent().appendingPathComponent("Sources/MediaCore/Brand")
let names = ["Mulberry", "Neutral", "Dusty Rose", "Sand", "Denim"]
let app = NSApplication.shared
app.appearance = NSAppearance(named: .darkAqua)
app.setActivationPolicy(.regular)
app.activate(ignoringOtherApps: true)
var selection = 0
while true {
    let name = names[selection]
    let key = name.lowercased().replacingOccurrences(of: " ", with: "_")
    let url = directory.appendingPathComponent("dock_\(key).png")
    guard let image = NSImage(contentsOf: url) else { fatalError("Missing \(url.path)") }
    app.applicationIconImage = image
    let panel = NSAlert()
    panel.icon = image
    panel.messageText = "Media Core · \(name)"
    panel.informativeText = "Check the icon in your Dock. Choose the next colour or close the preview."
    panel.addButton(withTitle: "Next colour")
    panel.addButton(withTitle: "Close").keyEquivalent = "\u{1b}"
    if panel.runModal() != .alertFirstButtonReturn { break }
    selection = (selection + 1) % names.count
}
