import SwiftUI
import UniformTypeIdentifiers
import WebKit

/// Serves `mata-media://media/<file>` from the collection's media store.
@MainActor
final class MediaSchemeHandler: NSObject, WKURLSchemeHandler {
    private let client: any MataCoreClient
    /// Tasks WebKit has not stopped yet; replying to a stopped task raises an
    /// Objective-C exception, so late async results must be dropped.
    private var liveTasks: Set<ObjectIdentifier> = []

    init(client: any MataCoreClient) {
        self.client = client
    }

    func webView(_ webView: WKWebView, start urlSchemeTask: any WKURLSchemeTask) {
        guard let url = urlSchemeTask.request.url, let filename = MediaURL.filename(from: url) else {
            urlSchemeTask.didFailWithError(URLError(.badURL))
            return
        }
        let id = ObjectIdentifier(urlSchemeTask)
        liveTasks.insert(id)
        let client = client
        Task { @MainActor in
            let result: Result<Data?, Error>
            do {
                result = .success(try await client.mediaData(named: filename))
            } catch {
                result = .failure(error)
            }
            guard self.liveTasks.remove(id) != nil else { return }
            switch result {
            case .success(let data?):
                let mime = UTType(filenameExtension: (filename as NSString).pathExtension)?.preferredMIMEType
                    ?? "application/octet-stream"
                let response = URLResponse(url: url, mimeType: mime, expectedContentLength: data.count, textEncodingName: nil)
                urlSchemeTask.didReceive(response)
                urlSchemeTask.didReceive(data)
                urlSchemeTask.didFinish()
            case .success(nil):
                urlSchemeTask.didFailWithError(URLError(.fileDoesNotExist))
            case .failure(let error):
                urlSchemeTask.didFailWithError(error)
            }
        }
    }

    func webView(_ webView: WKWebView, stop urlSchemeTask: any WKURLSchemeTask) {
        liveTasks.remove(ObjectIdentifier(urlSchemeTask))
    }
}

/// Anki-compatible rendering for notetypes without a native renderer.
public struct AnkiWebCardView: View {
    var html: String
    var client: any MataCoreClient
    var onPlaySound: @MainActor (String) -> Void
    var onTap: (@MainActor (Double) -> Void)?

    public init(
        html: String,
        client: any MataCoreClient,
        onPlaySound: @escaping @MainActor (String) -> Void,
        onTap: (@MainActor (Double) -> Void)? = nil
    ) {
        self.html = html
        self.client = client
        self.onPlaySound = onPlaySound
        self.onTap = onTap
    }

    public var body: some View {
        WebViewRepresentable(html: html, client: client, onPlaySound: onPlaySound, onTap: onTap)
    }
}

@MainActor
final class WebCardCoordinator: NSObject, WKNavigationDelegate, WKScriptMessageHandler {
    var onPlaySound: @MainActor (String) -> Void
    var onTap: (@MainActor (Double) -> Void)?
    var loadedHTML: String?

    init(onPlaySound: @escaping @MainActor (String) -> Void, onTap: (@MainActor (Double) -> Void)?) {
        self.onPlaySound = onPlaySound
        self.onTap = onTap
    }

    /// Taps the card's own scripts and links did not claim (see `AnkiHTMLDocument.tapScript`).
    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.name == AnkiHTMLDocument.tapMessage,
              let x = (message.body as? NSNumber)?.doubleValue, x.isFinite
        else { return }
        onTap?(min(max(x, 0), 1))
    }

    static func makeWebView(client: any MataCoreClient, coordinator: WebCardCoordinator) -> WKWebView {
        let config = WKWebViewConfiguration()
        // Cards must not persist cookies/storage or share them across collections.
        config.websiteDataStore = .nonPersistent()
        config.setURLSchemeHandler(MediaSchemeHandler(client: client), forURLScheme: MediaURL.scheme)
        config.userContentController.add(coordinator, name: AnkiHTMLDocument.tapMessage)
        let webView = WKWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = coordinator
        #if os(macOS)
        webView.setValue(false, forKey: "drawsBackground")
        #else
        webView.isOpaque = false
        webView.backgroundColor = .clear
        #endif
        return webView
    }

    func load(_ html: String, into webView: WKWebView) {
        guard html != loadedHTML else { return }
        loadedHTML = html
        webView.loadHTMLString(html, baseURL: MediaURL.baseURL)
    }

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationAction: WKNavigationAction,
        decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void
    ) {
        guard let url = navigationAction.request.url else {
            decisionHandler(.cancel)
            return
        }
        if let sound = AnkiHTMLDocument.soundFilename(from: url) {
            onPlaySound(sound)
            decisionHandler(.cancel)
            return
        }
        // Only the card document itself may load; links never navigate away.
        let isCardDocument = navigationAction.navigationType == .other
            && (url == MediaURL.baseURL || url.absoluteString == "about:blank")
        decisionHandler(isCardDocument ? .allow : .cancel)
    }
}

#if os(macOS)
struct WebViewRepresentable: NSViewRepresentable {
    var html: String
    var client: any MataCoreClient
    var onPlaySound: @MainActor (String) -> Void
    var onTap: (@MainActor (Double) -> Void)?

    func makeCoordinator() -> WebCardCoordinator { WebCardCoordinator(onPlaySound: onPlaySound, onTap: onTap) }

    func makeNSView(context: Context) -> WKWebView {
        WebCardCoordinator.makeWebView(client: client, coordinator: context.coordinator)
    }

    func updateNSView(_ webView: WKWebView, context: Context) {
        context.coordinator.onPlaySound = onPlaySound
        context.coordinator.onTap = onTap
        context.coordinator.load(html, into: webView)
    }
}
#else
struct WebViewRepresentable: UIViewRepresentable {
    var html: String
    var client: any MataCoreClient
    var onPlaySound: @MainActor (String) -> Void
    var onTap: (@MainActor (Double) -> Void)?

    func makeCoordinator() -> WebCardCoordinator { WebCardCoordinator(onPlaySound: onPlaySound, onTap: onTap) }

    func makeUIView(context: Context) -> WKWebView {
        WebCardCoordinator.makeWebView(client: client, coordinator: context.coordinator)
    }

    func updateUIView(_ webView: WKWebView, context: Context) {
        context.coordinator.onPlaySound = onPlaySound
        context.coordinator.onTap = onTap
        context.coordinator.load(html, into: webView)
    }
}
#endif
