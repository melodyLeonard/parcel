import Foundation
import UniformTypeIdentifiers

struct ShareFiles: Sendable {
    struct Item: Sendable {
        let url: URL
        var scope: URL?
    }

    private var manager: FileManager { .default }
    private let directory: URL

    private static func cacheURL() throws -> URL {
        let manager = FileManager.default
        if let group = Bundle.main.object(forInfoDictionaryKey: "ParcelShareGroup") as? String,
           let shared = manager.containerURL(forSecurityApplicationGroupIdentifier: group) {
            return shared.appendingPathComponent("Library/Caches", isDirectory: true)
        }
        return try manager.url(for: .cachesDirectory, in: .userDomainMask,
                               appropriateFor: nil, create: true)
    }

    init(cache: URL? = nil) throws {
        let cache = try cache ?? Self.cacheURL()
        let root = cache.appendingPathComponent("ParcelShare", isDirectory: true)
        directory = root.appendingPathComponent(UUID().uuidString, isDirectory: true)
        let keys: Set<URLResourceKey> = [.contentModificationDateKey, .isDirectoryKey, .isSymbolicLinkKey]
        let entries = try? manager.contentsOfDirectory(at: root, includingPropertiesForKeys: Array(keys))
        for entry in entries ?? [] where UUID(uuidString: entry.lastPathComponent) != nil {
            guard let attrs = try? entry.resourceValues(forKeys: keys),
                  attrs.isDirectory == true, attrs.isSymbolicLink == false,
                  let modified = attrs.contentModificationDate,
                  modified.timeIntervalSinceNow < -86400 else { continue }
            try? manager.removeItem(at: entry)
        }
    }

    func finish(_ items: [Item], delivered: Bool) {
        for item in items { item.scope?.stopAccessingSecurityScopedResource() }
        if !delivered { try? manager.removeItem(at: directory) }
    }

    private func destination(_ name: String) throws -> URL {
        let folder = directory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try manager.createDirectory(at: folder, withIntermediateDirectories: true,
                                    attributes: [.posixPermissions: 0o700])
        let leaf = (name as NSString).lastPathComponent
        guard !leaf.isEmpty, leaf != ".", leaf != "..", !leaf.contains("/"),
              !leaf.contains("\0") else { throw CocoaError(.fileReadInvalidFileName) }
        return folder.appendingPathComponent(leaf, isDirectory: false)
    }

    func text(_ string: String, name: String = "Text.txt") throws -> Item {
        let url = try destination(name)
        try Data(string.utf8).write(to: url, options: .withoutOverwriting)
        return Item(url: url)
    }

    private func file(_ source: URL, inPlace: Bool, suggested: String?, type: UTType?) throws -> Item {
        guard source.isFileURL else { throw CocoaError(.fileReadUnsupportedScheme) }
        let scope = source.startAccessingSecurityScopedResource() ? source : nil
        var coordinationError: NSError?
        var result: Result<URL, Error>?
        NSFileCoordinator().coordinate(readingItemAt: source, options: .withoutChanges,
                                       error: &coordinationError) { url in
            result = Result {
                let original = try source.resourceValues(forKeys: [.isSymbolicLinkKey, .isAliasFileKey])
                let attrs = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey,
                                                             .isDirectoryKey, .isPackageKey, .isAliasFileKey])
                guard original.isSymbolicLink == false, original.isAliasFile != true,
                      attrs.isSymbolicLink == false, attrs.isAliasFile != true else {
                    throw CocoaError(.fileReadUnsupportedScheme)
                }
                if attrs.isDirectory == true {
                    guard inPlace, attrs.isPackage == false else { throw CocoaError(.fileReadUnsupportedScheme) }
                    return url
                }
                guard attrs.isRegularFile == true else { throw CocoaError(.fileReadUnsupportedScheme) }
                let path = url.standardizedFileURL.path
                let temporary = path.hasPrefix("/private/var/folders/") || path.hasPrefix("/var/folders/")
                    || path.hasPrefix("/private/tmp/") || path.hasPrefix("/tmp/")
                    || path.contains("/tmp/") || path.contains("/Library/Caches/")
                if inPlace && !temporary { return url }

                var name = suggested ?? url.lastPathComponent
                if (name as NSString).pathExtension.isEmpty {
                    let suffix = type?.preferredFilenameExtension ?? url.pathExtension
                    if !suffix.isEmpty { name += "." + suffix }
                }
                let target = try destination(name)
                try manager.copyItem(at: url, to: target)
                return target
            }
        }
        do {
            if let coordinationError { throw coordinationError }
            guard let result else { throw CocoaError(.fileReadUnknown) }
            return try Item(url: result.get(), scope: scope)
        } catch {
            scope?.stopAccessingSecurityScopedResource()
            throw error
        }
    }

    func resolve(_ provider: NSItemProvider) async throws -> Item {
        let types = provider.registeredTypeIdentifiers.compactMap { UTType($0) }
        let suggested = provider.suggestedName
        if types.contains(.fileURL) || types.first?.conforms(to: .url) == true {
            return try await withCheckedThrowingContinuation { reply in
                _ = provider.loadObject(ofClass: URL.self) { url, error in
                    reply.resume(with: Result {
                        guard let url else { throw error ?? CocoaError(.fileReadUnknown) }
                        if !url.isFileURL { return try self.text(url.absoluteString, name: "Link.txt") }
                        return try self.file(url, inPlace: true, suggested: suggested, type: nil)
                    })
                }
            }
        }
        if types.first?.conforms(to: .plainText) == true && provider.canLoadObject(ofClass: String.self) {
            return try await withCheckedThrowingContinuation { reply in
                _ = provider.loadObject(ofClass: String.self) { string, error in
                    reply.resume(with: Result {
                        guard let string else { throw error ?? CocoaError(.fileReadUnknown) }
                        return try self.text(string)
                    })
                }
            }
        }
        let folder = types.first { $0.conforms(to: .folder) }
        if let type = folder ?? types.first(where: { $0.conforms(to: .data) }) {
            if folder != nil && !provider.hasRepresentationConforming(toTypeIdentifier: type.identifier, fileOptions: .openInPlace) {
                throw CocoaError(.fileReadUnsupportedScheme)
            }
            return try await withCheckedThrowingContinuation { reply in
                provider.loadInPlaceFileRepresentation(forTypeIdentifier: type.identifier) { url, inPlace, error in
                    reply.resume(with: Result {
                        guard let url else { throw error ?? CocoaError(.fileReadUnknown) }
                        // The provider may discard this URL as soon as the callback returns.
                        return try self.file(url, inPlace: inPlace, suggested: suggested, type: type)
                    })
                }
            }
        }
        throw CocoaError(.fileReadUnsupportedScheme)
    }
}
