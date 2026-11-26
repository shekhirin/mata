import Foundation
import Network
import Testing

@testable import MataCore

/// A loopback HTTP server that answers every request with 308 Permanent Redirect, the way
/// AnkiWeb answers `meta` to move an account to its sync host.
private final class RedirectServer: @unchecked Sendable {
    private let listener: NWListener
    private let queue = DispatchQueue(label: "redirect-server")
    private let lock = NSLock()
    private var paths: [String] = []
    private var reportedState = false
    let location: String

    init(location: String) throws {
        self.location = location
        listener = try NWListener(using: .tcp, on: .any)
    }

    var requests: [String] { lock.withLock { paths } }

    /// Starts listening and returns the bound port.
    func start() async throws -> UInt16 {
        listener.newConnectionHandler = { [self] connection in
            connection.start(queue: queue)
            connection.receive(minimumIncompleteLength: 1, maximumLength: 64 * 1024) { [self] data, _, _, _ in
                let head = String(decoding: data ?? Data(), as: UTF8.self)
                let path = head.split(separator: " ").dropFirst().first.map(String.init) ?? "?"
                lock.withLock { paths.append(path) }
                let reply = "HTTP/1.1 308 Permanent Redirect\r\nLocation: \(location)\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                connection.send(content: Data(reply.utf8), completion: .contentProcessed { _ in
                    connection.cancel()
                })
            }
        }
        return try await withCheckedThrowingContinuation { continuation in
            listener.stateUpdateHandler = { [self] state in
                lock.withLock {
                    guard !reportedState else { return }
                    switch state {
                    case .ready:
                        reportedState = true
                        continuation.resume(returning: listener.port?.rawValue ?? 0)
                    case .failed(let error):
                        reportedState = true
                        continuation.resume(throwing: error)
                    default:
                        break
                    }
                }
            }
            listener.start(queue: queue)
        }
    }

    func stop() { listener.cancel() }
}

@Test func syncTransportReturnsRedirectsInsteadOfFollowingThem() async throws {
    let server = try RedirectServer(location: "http://127.0.0.1:9/elsewhere/")
    let port = try await server.start()
    defer { server.stop() }

    let transport = URLSessionSyncTransport(session: URLSession(configuration: .ephemeral), timeout: 10)
    let response = try await Task.detached {
        try transport.post(url: "http://127.0.0.1:\(port)/sync/meta", headers: [], body: Data("{}".utf8))
    }.value

    #expect(response.status == 308)
    let location = response.headers.first { $0.name.caseInsensitiveCompare("Location") == .orderedSame }?.value
    #expect(location == "http://127.0.0.1:9/elsewhere/")
    #expect(server.requests == ["/sync/meta"], "URLSession must not re-send the request to the Location")
}
