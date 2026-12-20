import Foundation
import Testing
@testable import MediaCore

@MainActor
struct EpisodeAdvanceTests {
    private func player() -> PlayerModel {
        let model = PlayerModel(app: AppModel(), request: PlayRequest(itemID: "first"))
        model.outbox = ProgressOutbox(file: nil)
        model.item = Item(id: "first", type: "episode", title: "First", credits: Span(start: 850, end: 1000))
        model.next = Item(id: "second", type: "episode", title: "Second")
        model.phase = "playing"
        model.durationMs = 1_000_000
        model.positionMs = 250_000
        return model
    }

    @Test func completionRequiresCreditsOrNaturalEnd() {
        let model = player()
        #expect(!model.completesOnNext)
        model.positionMs = 850_000
        #expect(model.completesOnNext)
        model.item?.credits = nil
        #expect(!model.completesOnNext)
        model.phase = "ended"
        #expect(model.completesOnNext)
    }

    @Test func failedRequestKeepsCurrentEpisodeAndRetryTarget() async {
        let model = player()
        await model.switchEpisode(to: "second") { throw URLError(.timedOut) }
        #expect(model.item?.id == "first")
        #expect(model.request.itemID == "first")
        #expect(model.next?.id == "second")
        #expect(model.positionMs == 250_000)
        #expect(model.error == nil)
        #expect(model.nextError != nil)
        model.seek(toMs: 120_000)
        #expect(model.positionMs == 120_000)
        #expect(model.nextError == nil)
    }
}
