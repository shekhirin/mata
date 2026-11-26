import Foundation

extension MataCollection {
    /// Opens (or creates) the collection stored in `directory`.
    ///
    /// Opening runs SQLite setup synchronously; call it off the main actor.
    public static func open(directory: URL) throws -> MataCollection {
        try open(directory: directory.path(percentEncoded: false))
    }

    /// The media folder, for serving `mata-media://` requests from a `WKURLSchemeHandler`.
    public var mediaDirectoryURL: URL {
        URL(filePath: mediaDirectory(), directoryHint: .isDirectory)
    }
}
