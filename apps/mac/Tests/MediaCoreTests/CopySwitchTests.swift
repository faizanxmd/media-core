import Foundation
import Testing
@testable import MediaCore

@MainActor
struct CopySwitchTests {
    private func copy(_ id: String, edition: String = "cut", dur: Double? = 7200, pos: Int64? = nil) -> Item {
        Item(id: id, type: "movie", title: "Film", info: MediaInfo(dur: dur),
             watch: pos.map { WatchState(pos: $0, dur: 7_200_000) }, edition_id: edition)
    }

    private func player() -> PlayerModel {
        let model = PlayerModel(app: AppModel(), request: PlayRequest(itemID: "big"))
        model.outbox = ProgressOutbox(file: nil)
        model.item = copy("big")
        model.setCopies([copy("big"), copy("small"), copy("long", edition: "extended", dur: 9000, pos: 600_000)],
                        playing: "big")
        model.phase = "playing"
        model.playing = true
        model.durationMs = 7_200_000
        model.positionMs = 3_000_000
        return model
    }

    /// Nothing listens there: only the player's own state is looked at.
    private func options(_ startMs: Int64) -> OpenOptions {
        OpenOptions(url: "core://127.0.0.1:1/film", authorization: nil, startMs: startMs, audioLanguages: [],
                    subtitleLanguages: [], subtitlesOn: nil, sidecars: [])
    }

    @Test func aCopyReadsAsTheServerSendsIt() throws {
        let json = """
        {"copies": [{"id": "a", "type": "movie", "title": "Film", "size": 54200000000, "edition_id": "e1",
          "edition": "Extended", "asked": true,
          "info": {"res": "4K", "hdr": "HDR10", "audio": "TrueHD 7.1", "mbps": 59.6}},
         {"id": "b", "type": "movie", "title": "Film", "edition_id": "e1"}]}
        """
        let copies = try #require(try JSONDecoder().decode(CopyList.self, from: Data(json.utf8)).copies)
        #expect(copies[0].copyName == "4K · HDR10 · Extended")
        #expect(copies[0].copyDetail == "TrueHD 7.1 · 60 Mb/s · \(Format.bytes(54_200_000_000))")
        #expect(copies[1].copyName == "Copy" && copies[1].copyDetail.isEmpty)
        let model = player()
        model.setCopies(copies, playing: "another-id-of-a")
        #expect(model.copyID == "a")
    }

    @Test func sameCutIsOneEditionOrOneLength() {
        #expect(copy("a", dur: nil).sameCut(as: copy("b", dur: 9000)))
        #expect(copy("a").sameCut(as: copy("b", edition: "other", dur: 7202)))
        #expect(!copy("a").sameCut(as: copy("b", edition: "other", dur: 7203)))
        #expect(!copy("a", dur: nil).sameCut(as: copy("b", edition: "other", dur: nil)))
    }

    @Test func aSwitchStartsWhereThatCutIs() {
        let model = player()
        #expect(model.startMs(in: model.copies[1]) == 3_000_000)
        #expect(model.startMs(in: model.copies[2]) == 597_000)
        model.phase = "ended"
        #expect(model.startMs(in: model.copies[1]) == 0)
    }

    @Test func switchingKeepsThePlaceThePauseAndWhatPlaysNext() {
        let model = player()
        defer { model.close() }
        model.next = Item(id: "next", type: "episode", title: "Next")
        model.playing = false
        let start = model.startMs(in: model.copies[1])
        model.play(copy: model.copies[1], startMs: start, options: options(start))
        #expect(model.item?.id == "small" && model.copyID == "small" && model.request.itemID == "small")
        #expect(model.positionMs == 3_000_000)
        #expect(!model.playing)
        #expect(model.next?.id == "next")
        #expect(model.copies.count == 3)
        #expect(model.copies[0].positionMs == 3_000_000)
    }

    @Test func aFailedSwitchLeavesTheFilmPlaying() async {
        let model = player()
        model.showCopies = true
        model.pickCopy(model.copies[0])
        #expect(!model.showCopies)
        model.pickCopy(model.copies[1])
        // There is no server to play it from.
        for _ in 0..<100 where model.copyError == nil { try? await Task.sleep(for: .milliseconds(10)) }
        #expect(model.copyError != nil)
        #expect(model.item?.id == "big" && model.copyID == "big")
        #expect(model.playing && model.positionMs == 3_000_000 && model.error == nil)
    }

    @Test func onlyOneListIsOpen() {
        let model = player()
        model.perform(.copies)
        #expect(model.showCopies && model.showsList)
        model.perform(.audio)
        #expect(model.showAudio && !model.showCopies)
        model.perform(.escape)
        #expect(!model.showsList)
    }
}
