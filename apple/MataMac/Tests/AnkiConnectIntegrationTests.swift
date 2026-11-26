import Foundation
import Testing
import MataCore
@testable import Mata

/// Collects GUI callbacks, which arrive on the Rust collection worker thread.
private final class GuiRecorder: Sendable {
    private let state = Mutex<[AnkiConnectGuiRequest]>([])
    func record(_ request: AnkiConnectGuiRequest) { state.withLock { $0.append(request) } }
    var requests: [AnkiConnectGuiRequest] { state.withLock { $0 } }
}

/// Minimal lock for the recorder (the Synchronization module needs macOS 15).
private final class Mutex<Value>: @unchecked Sendable {
    private var value: Value
    private let lock = NSLock()
    init(_ value: Value) { self.value = value }
    func withLock<R>(_ body: (inout Value) -> R) -> R {
        lock.lock()
        defer { lock.unlock() }
        return body(&value)
    }
}

private struct Reply: Decodable {
    let result: AnyJSON
    let error: String?
}

/// Just enough JSON to check AnkiConnect results without fixing their exact shapes.
private enum AnyJSON: Decodable {
    case null, bool(Bool), number(Double), string(String), array([AnyJSON]), object([String: AnyJSON])

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let v = try? c.decode(Bool.self) { self = .bool(v) }
        else if let v = try? c.decode(Double.self) { self = .number(v) }
        else if let v = try? c.decode(String.self) { self = .string(v) }
        else if let v = try? c.decode([AnyJSON].self) { self = .array(v) }
        else { self = .object(try c.decode([String: AnyJSON].self)) }
    }

    var strings: [String] {
        guard case .array(let items) = self else { return [] }
        return items.compactMap { if case .string(let s) = $0 { s } else { nil } }
    }
}

/// Drives the app's AnkiConnect service the way Yomitan does when mining a word.
@MainActor
@Suite(.serialized) struct AnkiConnectIntegrationTests {
    @Test func yomitanMiningSequence() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: "mata-ac-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: directory) }
        let collection = try MataCollection.open(directory: directory)
        let recorder = GuiRecorder()
        let service = AnkiConnectService(collection: collection) { recorder.record($0) }

        let status = service.start(bindAddress: "127.0.0.1:0", allowedOrigins: ["chrome-extension://yomitan"])
        guard case .running(let address) = status else {
            Issue.record("AnkiConnect did not start: \(status)")
            return
        }
        defer { Task { await service.stop() } }
        let endpoint = URL(string: "http://\(address)/")!

        func call(_ action: String, _ params: String = "{}") async throws -> Reply {
            var request = URLRequest(url: endpoint)
            request.httpMethod = "POST"
            request.setValue("chrome-extension://yomitan", forHTTPHeaderField: "Origin")
            request.httpBody = Data(#"{"action":"\#(action)","version":6,"params":\#(params)}"#.utf8)
            let (data, response) = try await URLSession.shared.data(for: request)
            #expect((response as? HTTPURLResponse)?.statusCode == 200)
            return try JSONDecoder().decode(Reply.self, from: data)
        }

        let version = try await call("version")
        #expect(version.error == nil)
        if case .number(let v) = version.result { #expect(v == 6) } else { Issue.record("version: \(version.result)") }

        let decks = try await call("deckNames")
        #expect(decks.result.strings.contains("Default"))

        let models = try await call("modelNames")
        #expect(models.result.strings.contains("Basic"))

        let note = #"{"deckName":"Default","modelName":"Basic","fields":{"Front":"読書","Back":"reading"},"tags":["yomitan"]}"#
        let canAdd = try await call("canAddNotes", #"{"notes":[\#(note)]}"#)
        guard case .array(let flags) = canAdd.result, case .bool(true)? = flags.first else {
            Issue.record("canAddNotes: \(canAdd.result) \(canAdd.error ?? "")")
            return
        }

        let added = try await call("addNote", #"{"note":\#(note)}"#)
        #expect(added.error == nil)
        guard case .number = added.result else {
            Issue.record("addNote: \(added.result) \(added.error ?? "")")
            return
        }

        let again = try await call("canAddNotes", #"{"notes":[\#(note)]}"#)
        if case .array(let flags) = again.result { #expect(flags.first.map { if case .bool(false) = $0 { true } else { false } } == true) }

        let browse = try await call("guiBrowse", #"{"query":"deck:Default 読書"}"#)
        #expect(browse.error == nil)
        let received = recorder.requests
        #expect(received.contains { if case .browse(let query, let ids) = $0 { query == "deck:Default 読書" && ids.count == 1 } else { false } })
    }

    @Test func disabledConfigurationStopsServer() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: "mata-ac-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: directory) }
        let collection = try MataCollection.open(directory: directory)
        let service = AnkiConnectService(collection: collection) { _ in }
        guard case .running = service.start(bindAddress: "127.0.0.1:0", allowedOrigins: []) else {
            Issue.record("did not start")
            return
        }
        let status = await service.apply(AnkiConnectConfiguration(enabled: false, port: 8765, allowedOrigins: []))
        #expect(status == .disabled)
        let invalid = await service.apply(AnkiConnectConfiguration(enabled: true, port: 0, allowedOrigins: []))
        #expect(invalid == .failed("Port 0 is outside 1–65535."))
    }
}
