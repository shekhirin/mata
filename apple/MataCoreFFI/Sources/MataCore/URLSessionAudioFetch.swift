import Foundation

/// Word-audio downloads through `URLSession`. Rust calls `get` on a lookup thread of its
/// own and expects it to block; redirects are followed (JapanesePod101 sends every hit to
/// its CDN). Lookups are public data, so no cookies or cache are kept.
public final class URLSessionAudioFetch: AudioHttpFetch, Sendable {
    private let session: URLSession
    private let timeout: TimeInterval

    public init(session: URLSession = URLSession(configuration: .ephemeral), timeout: TimeInterval = 20) {
        self.session = session
        self.timeout = timeout
    }

    public func get(url: String) throws -> HttpResponse {
        guard let target = URL(string: url) else {
            throw MataFfiError.InvalidInput(message: "invalid audio URL \(url)")
        }
        let result = ResultBox()
        let done = DispatchSemaphore(value: 0)
        let task = session.dataTask(with: URLRequest(url: target, timeoutInterval: timeout)) { data, response, error in
            result.set(data: data, response: response, error: error)
            done.signal()
        }
        task.resume()
        done.wait()
        return try result.httpResponse()
    }
}
