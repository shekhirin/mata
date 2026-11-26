import Foundation

/// Sync HTTP through `URLSession`: system TLS trust, proxies and App Transport Security,
/// which AnkiWeb (HTTPS) needs. Rust calls `post` on the collection's worker thread and
/// expects it to block until the response arrives, so this waits on a semaphore; the
/// session's delegate queue completes the request, so the wait cannot deadlock.
public final class URLSessionSyncTransport: SyncHttpTransport, Sendable {
    private let session: URLSession
    private let timeout: TimeInterval

    /// `timeout` bounds each request; a full upload of a large collection may need minutes.
    public init(session: URLSession = .shared, timeout: TimeInterval = 300) {
        self.session = session
        self.timeout = timeout
    }

    public func post(url: String, headers: [HttpHeader], body: Data) throws -> HttpResponse {
        guard let target = URL(string: url) else {
            throw MataFfiError.InvalidInput(message: "invalid sync URL \(url)")
        }
        var request = URLRequest(url: target, timeoutInterval: timeout)
        request.httpMethod = "POST"
        request.httpBody = body
        for header in headers {
            request.setValue(header.value, forHTTPHeaderField: header.name)
        }

        let result = ResultBox()
        let done = DispatchSemaphore(value: 0)
        let task = session.dataTask(with: request) { data, response, error in
            result.set(data: data, response: response, error: error)
            done.signal()
        }
        task.resume()
        done.wait()
        return try result.httpResponse()
    }
}

/// Hands the completion handler's values to the blocked caller.
private final class ResultBox: @unchecked Sendable {
    // Written once by the completion handler before `signal()`, read after `wait()`; the
    // semaphore orders the accesses, the lock documents it.
    private let lock = NSLock()
    private var data: Data?
    private var urlResponse: URLResponse?
    private var error: Error?

    func set(data: Data?, response: URLResponse?, error: Error?) {
        lock.withLock {
            self.data = data
            self.urlResponse = response
            self.error = error
        }
    }

    func httpResponse() throws -> HttpResponse {
        try lock.withLock {
            if let error {
                throw MataFfiError.Network(message: error.localizedDescription)
            }
            guard let http = urlResponse as? HTTPURLResponse else {
                throw MataFfiError.Network(message: "not an HTTP response")
            }
            let headers = http.allHeaderFields.compactMap { key, value -> HttpHeader? in
                guard let name = key as? String else { return nil }
                return HttpHeader(name: name, value: "\(value)")
            }
            return HttpResponse(
                status: UInt16(clamping: http.statusCode),
                headers: headers,
                body: data ?? Data()
            )
        }
    }
}
