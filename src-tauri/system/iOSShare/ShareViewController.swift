import SwiftUI
import UniformTypeIdentifiers
import Security
import QuickLookThumbnailing

private struct Attachment {
    let url: URL
    let name: String
    let size: Int64

    static func load(_ provider: NSItemProvider, in folder: URL) async throws -> Attachment {
        let types = provider.registeredTypeIdentifiers.compactMap { UTType($0) }
        let directory = folder.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let target = directory.appendingPathComponent("data")

        func item(_ type: UTType) async throws -> NSSecureCoding? {
            try await withCheckedThrowingContinuation { continuation in
                provider.loadItem(forTypeIdentifier: type.identifier, options: nil) { value, error in
                    if let error { continuation.resume(throwing: error) }
                    else { continuation.resume(returning: value) }
                }
            }
        }

        func copy(_ url: URL) throws -> String {
            guard url.isFileURL else { throw CocoaError(.fileReadUnsupportedScheme) }
            let access = url.startAccessingSecurityScopedResource()
            defer { if access { url.stopAccessingSecurityScopedResource() } }
            let meta = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey])
            guard meta.isRegularFile == true, meta.isSymbolicLink != true else {
                throw CocoaError(.fileReadUnsupportedScheme)
            }
            try FileManager.default.copyItem(at: url, to: target)
            return url.lastPathComponent
        }

        var name: String
        if types.contains(.fileURL), let url = try await item(.fileURL) as? URL {
            name = try copy(url)
        } else if let type = types.first(where: { $0.conforms(to: .data) && !$0.conforms(to: .url) && ![.plainText, .utf8PlainText, .text].contains($0) }) {
            let displayName = provider.suggestedName
            name = try await withCheckedThrowingContinuation { continuation in
                provider.loadFileRepresentation(forTypeIdentifier: type.identifier) { url, error in
                    do {
                        guard let url else { throw error ?? CocoaError(.fileReadUnknown) }
                        let actual = try copy(url)
                        var suggested = displayName ?? actual
                        if (suggested as NSString).pathExtension.isEmpty,
                           let ext = type.preferredFilenameExtension { suggested += "." + ext }
                        continuation.resume(returning: suggested)
                    } catch { continuation.resume(throwing: error) }
                }
            }
        } else if provider.hasItemConformingToTypeIdentifier(UTType.url.identifier),
                  let url = try await item(.url) as? URL {
            if url.isFileURL {
                name = try copy(url)
            } else {
                name = "Link.txt"
                try Data(url.absoluteString.utf8).write(to: target)
            }
        } else if let type = types.first(where: { $0.conforms(to: .text) }),
                  let text = try await item(type) as? String {
            name = "Text.txt"
            try Data(text.utf8).write(to: target)
        } else {
            throw CocoaError(.fileReadUnsupportedScheme)
        }
        name = name.components(separatedBy: CharacterSet(charactersIn: "/\\:*?\"<>|").union(.controlCharacters)).joined(separator: "-")
        let bytes = try FileManager.default.attributesOfItem(atPath: target.path)[.size] as? NSNumber
        return Attachment(url: target, name: name, size: bytes?.int64Value ?? 0)
    }
}

private struct Peer: Decodable, Identifiable {
    let id, name: String
    let kind: String?
    let nearby: Bool
}

private struct Transfer: Decodable, Identifiable {
    let peer, peer_id: String
    let id, bytes, size: Int64
    let pending_bytes, resumed_bytes, elapsed_ms: Int64?
    let route: String?
    let phase: String
    let error: String?
    let can_pause, paused_by_peer: Bool

    var finished: Bool { ["complete", "declined", "cancelled", "failed"].contains(phase) }

    var status: String {
        switch phase {
        case "waiting": return "Waiting for approval"
        case "complete": return "Sent"
        case "paused": return paused_by_peer ? "Paused by recipient" : "Paused"
        case "transferring": return "\(Int(progress * 100))%"
        default: return phase.capitalized
        }
    }

    var displayedBytes: Int64 {
        guard phase == "transferring" || phase == "paused" else { return bytes }
        return min(size, bytes + (pending_bytes ?? 0))
    }

    var progress: Double {
        min(0.99, Double(displayedBytes) / Double(max(size, 1)))
    }

    private var path: String? {
        switch route ?? "" {
        case "Apple direct TLS": return "Apple Direct"
        case "LAN TLS", "Direct QUIC (local IP)": return "Local network"
        case "Direct QUIC (public IP)": return "Direct internet"
        case "Relay QUIC": return "Internet relay"
        case "QUIC", "Mixed paths": return route
        default: return nil
        }
    }

    private var duration: String? {
        guard phase == "complete", let ms = elapsed_ms else { return nil }
        if ms == 0 { return "<1 ms" }
        if ms < 1000 { return "\(ms) ms" }
        if ms < 60_000 { return String(format: "%.2f s", Double(ms) / 1000) }
        let seconds = (ms + 500) / 1000
        let hours = seconds / 3600
        return (hours > 0 ? "\(hours)h " : "") + "\(seconds / 60 % 60)m \(seconds % 60)s"
    }

    private var speed: String? {
        guard phase == "complete" || phase == "transferring", let ms = elapsed_ms, ms > 0 else { return nil }
        let rate = Double(displayedBytes - (resumed_bytes ?? 0)) * 1000 / Double(ms)
        if rate <= 0 { return nil }
        if rate < 1 { return "<1 B/s" }
        if rate < 1e3 { return "\(Int(rate.rounded())) B/s" }
        if rate < 1e6 { return String(format: "%.1f KB/s", rate / 1e3) }
        if rate < 1e9 { return String(format: "%.1f MB/s", rate / 1e6) }
        return String(format: "%.1f GB/s", rate / 1e9)
    }

    var summary: String {
        [path, speed, duration].compactMap { $0 }.joined(separator: " · ")
    }
}

private struct Reply: Decodable {
    let peers: [Peer]?
    let transfers: [Transfer]?
    let id: Int64?
    let ids: [Int64]?
    let max_recipients: Int?
    let error: String?
}

private actor Engine {
    func request(_ action: String, _ args: [String: Any] = [:]) throws -> Reply {
        var fields = args
        fields["action"] = action
        let data = try JSONSerialization.data(withJSONObject: fields)
        guard let raw = parcel_share_request(String(decoding: data, as: UTF8.self)) else {
            throw CocoaError(.coderInvalidValue)
        }
        defer { parcel_share_free(raw) }
        let result = try JSONDecoder().decode(Reply.self, from: Data(String(cString: raw).utf8))
        if let error = result.error { throw NSError(domain: "Parcel", code: 1, userInfo: [NSLocalizedDescriptionKey: error]) }
        return result
    }

    func start() throws -> String? {
        let dir = try FileManager.default.url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
        let group = Bundle.main.object(forInfoDictionaryKey: "ParcelKeychainGroup") as? String
        let query: [CFString:Any] = [
            kSecClass: kSecClassGenericPassword, kSecAttrService: "dev.parcel.transfer.peers",
            kSecAttrAccount: "share", kSecAttrAccessGroup: group ?? "", kSecReturnData: true
        ]
        var result: CFTypeRef?
        SecItemCopyMatching(query as CFDictionary, &result)
        let book = (result as? Data).flatMap { try? PropertyListSerialization.propertyList(from: $0, format: nil) as? [String:Any] }
        let contacts = dir.appendingPathComponent("devices")
        if let data = book?["devices"] as? Data, !data.isEmpty {
            try data.write(to: contacts, options: .atomic)
        } else if FileManager.default.fileExists(atPath: contacts.path) {
            try FileManager.default.removeItem(at: contacts)
        }
        let name = book?["name"] as? String ?? "Parcel"
        _ = try request("start", ["folder": dir.path, "name": name])
        return book?["id"] as? String
    }
}

@MainActor private final class Share: ObservableObject {
    @Published var attachments = [Attachment]()
    @Published var peers = [Peer]()
    @Published var selected = [Peer]()
    @Published var current = [Transfer]()
    @Published var sent = [Transfer]()
    @Published var failure: String?
    @Published var ready = false
    @Published var sending = false
    @Published var limit = 1
    private var task: Task<Void, Never>?
    private let engine = Engine()
    private let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    weak var context: NSExtensionContext?
    private var closing = false

    var delivered: Bool {
        sent.count + 1 == attachments.count && !current.isEmpty && current.allSatisfy { $0.phase == "complete" }
    }

    var finished: Bool {
        sending && !current.isEmpty && current.allSatisfy(\.finished)
            && (delivered || current.contains { $0.phase != "complete" })
    }

    func begin(_ context: NSExtensionContext) {
        self.context = context
        let items = context.inputItems.compactMap { $0 as? NSExtensionItem }.flatMap { $0.attachments ?? [] }
        task = Task {
            do {
                guard (1...16).contains(items.count) else { failure = "Select between 1 and 16 files."; return }
                async let local = engine.start()
                for item in items {
                    attachments.append(try await Attachment.load(item, in: folder))
                    try Task.checkCancellation()
                }
                let own = try await local
                while !Task.isCancelled {
                    let reply = try await engine.request("status")
                    try Task.checkCancellation()
                    let devices = (reply.peers ?? []).filter { $0.id != own }
                    limit = items.count == 1 ? max(1, reply.max_recipients ?? 1) : 1
                    selected = selected.compactMap { peer in devices.first { $0.id == peer.id } }
                    peers = devices
                    ready = true
                    try await Task.sleep(for: .milliseconds(550))
                }
            } catch { if !Task.isCancelled { failure = error.localizedDescription } }
        }
    }

    func toggle(_ peer: Peer) {
        guard ready, !sending, !closing, peers.contains(where: { $0.id == peer.id }) else { return }
        if let index = selected.firstIndex(where: { $0.id == peer.id }) {
            selected.remove(at: index)
        } else if limit == 1 {
            selected = [peer]
        } else if selected.count < limit {
            selected.append(peer)
        }
    }

    func send() {
        guard ready, !sending, !closing, failure == nil, (1...limit).contains(selected.count) else { return }
        let peers = selected.map(\.id)
        sending = true
        task?.cancel()
        task = Task {
            do {
                for item in attachments {
                    try Task.checkCancellation()
                    let ids: [Int64]
                    if attachments.count == 1 {
                        let reply = try await engine.request("send_many", ["peers": peers, "path": item.url.path, "name": item.name])
                        ids = reply.ids ?? []
                    } else {
                        let reply = try await engine.request("send", ["peer": peers[0], "path": item.url.path, "name": item.name])
                        ids = reply.id.map { [$0] } ?? []
                    }
                    guard ids.count == peers.count, Set(ids).count == ids.count else { throw CocoaError(.coderInvalidValue) }
                    while !Task.isCancelled {
                        let reply = try await engine.request("status")
                        try Task.checkCancellation()
                        current = try zip(ids, peers).map { id, peer in
                            guard let transfer = reply.transfers?.first(where: { $0.id == id && $0.peer_id == peer }) else {
                                throw CocoaError(.fileReadUnknown)
                            }
                            return transfer
                        }
                        if current.allSatisfy(\.finished) {
                            guard current.allSatisfy({ $0.phase == "complete" }) else { return }
                            if delivered {
                                try await Task.sleep(for: .milliseconds(1200))
                                close()
                                return
                            }
                            sent.append(current[0])
                            current = []
                            break
                        }
                        try await Task.sleep(for: .milliseconds(250))
                    }
                }
            } catch { if !Task.isCancelled { failure = error.localizedDescription } }
        }
    }

    func pause(_ transfer: Transfer) {
        guard !closing, transfer.can_pause, !transfer.paused_by_peer else { return }
        Task {
            _ = try? await engine.request("pause", ["id": transfer.id, "paused": transfer.phase != "paused"])
        }
    }

    func close() {
        guard !closing else { return }
        let success = delivered || (finished && current.contains { $0.phase == "complete" })
        closing = true
        task?.cancel()
        Task {
            _ = try? await engine.request("close")
            try? FileManager.default.removeItem(at: folder)
            if success { context?.completeRequest(returningItems: nil) }
            else { context?.cancelRequest(withError: CocoaError(.userCancelled)) }
        }
    }
}

private let parcelBlue = Color(red: 0.145, green: 0.329, blue: 0.957)
private let paper = Color(uiColor: UIColor { traits in
    traits.userInterfaceStyle == .dark ? .black : UIColor(red: 0.97, green: 0.976, blue: 0.99, alpha: 1)
})
private let surface = Color(uiColor: .secondarySystemGroupedBackground)
private let cardBorder = Color(uiColor: .separator).opacity(0.42)

private struct DeviceButton: View {
    let peer: Peer
    let selected, duplicate: Bool
    let toggle: () -> Void
    @Environment(\.colorScheme) private var scheme

    private var glyph: (symbol: String, color: Color) {
        let name = peer.kind ?? peer.name.lowercased()
        if ["ipad", "tablet", "galaxy tab"].contains(where: name.contains) {
            return ("ipad", scheme == .dark ? .orange : Color(red: 0.84, green: 0.32, blue: 0.04))
        }
        if ["phone", "pixel", "android", "galaxy", "oneplus", "xiaomi", "ios"].contains(where: name.contains) {
            return ("iphone", scheme == .dark ? .purple : Color(red: 0.47, green: 0.28, blue: 0.84))
        }
        if ["laptop", "book", "thinkpad"].contains(where: name.contains) {
            return ("laptopcomputer", scheme == .dark ? .blue : parcelBlue)
        }
        return ("display", scheme == .dark ? .mint : Color(red: 0.05, green: 0.47, blue: 0.33))
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 16, style: .continuous)
        let device = glyph
        let suffix = peer.id.prefix(6).uppercased()
        let label = peer.name + (duplicate ? ", " + suffix : "")
        Button(action: toggle) {
            VStack(spacing: 10) {
                Image(systemName: device.symbol)
                    .resizable().scaledToFit().frame(width: 27, height: 27)
                    .foregroundStyle(device.color)
                    .frame(width: 32, height: 32)
                    .overlay(alignment: .bottomTrailing) {
                        if peer.nearby {
                            Circle().fill(scheme == .dark ? .mint : Color(red: 0.06, green: 0.57, blue: 0.37))
                                .frame(width: 8, height: 8).offset(x: 5, y: 1)
                        }
                    }
                VStack(spacing: 2) {
                    Text(peer.name).font(.subheadline.weight(.semibold)).lineLimit(2).truncationMode(.middle)
                    if duplicate { Text(suffix).font(.caption.monospaced()).foregroundStyle(.secondary) }
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, minHeight: 122)
            .background(parcelBlue.opacity(selected ? (scheme == .dark ? 0.2 : 0.08) : 0), in: shape)
            .background(surface, in: shape)
            .overlay(shape.strokeBorder(selected ? parcelBlue : cardBorder, lineWidth: selected ? 1.6 : 1))
            .overlay(alignment: .topTrailing) {
                Circle().fill(selected ? parcelBlue : Color.clear)
                    .frame(width: 18, height: 18)
                    .overlay {
                        if selected {
                            Image(systemName: "checkmark").font(.system(size: 10, weight: .bold)).foregroundStyle(.white)
                        } else { Circle().strokeBorder(Color(uiColor: .secondaryLabel), lineWidth: 1.4) }
                    }
                    .padding(12)
            }
            .contentShape(shape)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label + (peer.nearby ? ", nearby" : ", saved"))
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

private struct AttachmentPreview: View {
    let item: Attachment
    let count: Int
    @Environment(\.displayScale) private var scale
    @State private var preview: UIImage?

    private var type: UTType { UTType(filenameExtension: (item.name as NSString).pathExtension) ?? .data }

    private var icon: String {
        if count > 1 { return "doc.on.doc.fill" }
        if type.conforms(to: .movie) { return "play.circle.fill" }
        if type.conforms(to: .audio) { return "music.note" }
        if type.conforms(to: .image) { return "photo" }
        if type.conforms(to: .pdf) { return "book.closed" }
        return "doc.fill"
    }

    var body: some View {
        Group {
            if let preview { Image(uiImage: preview).resizable().scaledToFill() }
            else { Image(systemName: icon).font(.title2).foregroundStyle(.secondary) }
        }
        .frame(width: 44, height: 44)
        .background(Color.blue.opacity(0.12))
        .clipShape(RoundedRectangle(cornerRadius: 6))
        .accessibilityHidden(true)
        .task(id: item.url) {
            guard count == 1 else { return }
            let request = QLThumbnailGenerator.Request(fileAt: item.url, size: CGSize(width: 44, height: 44),
                                                       scale: scale, representationTypes: .thumbnail)
            request.contentType = type
            preview = try? await QLThumbnailGenerator.shared.generateBestRepresentation(for: request).uiImage
        }
    }
}

private struct PickerView: View {
    @ObservedObject var share: Share
    @Environment(\.dynamicTypeSize) private var textSize

    var body: some View {
        GeometryReader { proxy in
            let inset: CGFloat = proxy.size.width < 355 ? 14 : 20
            VStack(spacing: 0) {
                HStack(spacing: 9) {
                    Image(uiImage: UIImage(named: "icon") ?? UIImage()).resizable().frame(width: 30, height: 30)
                        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .accessibilityHidden(true)
                    Text("Parcel").font(.title3.bold()).accessibilityAddTraits(.isHeader)
                    Spacer()
                    Button(action: share.close) {
                        Image(systemName: share.finished ? "checkmark" : "xmark")
                            .font(.body.weight(.medium)).foregroundStyle(.secondary).frame(width: 44, height: 44)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(share.finished ? "Done" : "Cancel")
                }
                .padding(.leading, inset + 2).padding(.trailing, inset - 2).frame(minHeight: 72)
                if share.sending || share.failure != nil {
                    ScrollView {
                        VStack(spacing: 12) {
                            if let item = share.attachments.first, share.ready { summary(item) }
                            if let failure = share.failure {
                                Label(failure, systemImage: "exclamationmark.circle").foregroundStyle(.red)
                            }
                            if share.sending { transfers }
                        }
                        .padding(.horizontal, inset)
                    }
                } else {
                    devices.padding(.horizontal, inset)
                    if let item = share.attachments.first, share.ready {
                        let shape = RoundedRectangle(cornerRadius: 16, style: .continuous)
                        let layout = textSize.isAccessibilitySize || proxy.size.width < 350
                            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 12))
                            : AnyLayout(HStackLayout(spacing: 10))
                        layout {
                            summary(item)
                            sendButton(compact: proxy.size.width < 440)
                        }
                        .padding(.horizontal, 15).padding(.vertical, 12).frame(minHeight: 82)
                        .background(surface, in: shape)
                        .overlay(shape.strokeBorder(cardBorder))
                        .padding(.horizontal, inset)
                        .padding(.top, 12).padding(.bottom, 24)
                    }
                }
            }
            .background(paper.ignoresSafeArea())
        }
    }

    @ViewBuilder private var devices: some View {
        if share.peers.isEmpty {
            VStack(spacing: 12) {
                ProgressView()
                Text(share.ready ? "Open Parcel on another device." : "Preparing…")
                    .font(.subheadline).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            ScrollView {
                LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 12),
                                         count: textSize.isAccessibilitySize ? 1 : 2), spacing: 12) {
                    ForEach(share.peers) { peer in
                        let selected = share.selected.contains { $0.id == peer.id }
                        let duplicate = share.peers.contains { $0.id != peer.id && $0.name == peer.name }
                        DeviceButton(peer: peer, selected: selected, duplicate: duplicate) {
                            share.toggle(peer)
                        }
                        .disabled(!selected && share.limit > 1 && share.selected.count >= share.limit)
                    }
                }
                .padding(.top, 1)
            }
        }
    }

    private func summary(_ item: Attachment) -> some View {
        let count = share.attachments.count
        let bytes = share.attachments.reduce(0) { $0 + $1.size }
        return HStack(spacing: 12) {
            AttachmentPreview(item: item, count: count)
            VStack(alignment: .leading, spacing: 4) {
                Text(count == 1 ? item.name : "\(count) files")
                    .font(.subheadline.weight(.semibold)).lineLimit(2).truncationMode(.middle)
                Text(ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file))
                    .font(.footnote).foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func sendButton(compact: Bool) -> some View {
        let count = share.selected.count
        return Button(action: share.send) {
            HStack(spacing: 8) {
                Text("Send").font(.subheadline.weight(.semibold))
                if count > 0 && share.limit > 1 {
                    Text("\(count)").font(.footnote.bold()).foregroundStyle(parcelBlue)
                        .frame(minWidth: 22, minHeight: 22).background(.white, in: Circle())
                }
                if !compact { Image(systemName: "arrow.right").font(.subheadline.weight(.medium)) }
            }
            .fixedSize().padding(.horizontal, 16).frame(minWidth: 76, minHeight: 44)
            .foregroundStyle(.white).background(parcelBlue, in: Capsule())
        }
        .buttonStyle(.plain)
        .opacity(count == 0 ? 0.5 : 1).disabled(count == 0)
        .accessibilityLabel(count == 0 ? "Select a device" : count == 1 ? "Send to 1 device" : "Send to \(count) devices")
    }

    @ViewBuilder private var transfers: some View {
        Divider()
        if share.current.isEmpty && share.failure == nil { ProgressView().padding() }
        ForEach(share.current) { transfer in
            let duplicate = share.selected.contains { $0.name == transfer.peer && $0.id != transfer.peer_id }
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(transfer.peer + (duplicate ? " · " + transfer.peer_id.prefix(6).uppercased() : ""))
                            .font(.subheadline.weight(.semibold))
                        if share.attachments.count > 1 {
                            Text(share.attachments[share.sent.count].name).font(.footnote).lineLimit(1).truncationMode(.middle)
                        }
                        Text(transfer.status).font(.footnote).foregroundStyle(.secondary)
                    }
                    Spacer()
                    if transfer.can_pause && !transfer.paused_by_peer && ["paused", "transferring"].contains(transfer.phase) {
                        Button { share.pause(transfer) } label: {
                            Image(systemName: transfer.phase == "paused" ? "play.fill" : "pause.fill")
                                .frame(width: 44, height: 44).background(surface, in: Circle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel((transfer.phase == "paused" ? "Resume to " : "Pause to ") + transfer.peer)
                    } else if transfer.phase == "complete" {
                        Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
                    } else if !transfer.finished { ProgressView() }
                }
                if transfer.phase == "transferring" || transfer.phase == "paused" {
                    ProgressView(value: transfer.progress).tint(parcelBlue)
                        .accessibilityLabel("Transfer to \(transfer.peer)")
                        .accessibilityValue("\(Int(transfer.progress * 100))%" + (transfer.displayedBytes > transfer.bytes ? ", verification pending" : ""))
                }
                if let error = transfer.error { Text(error).font(.footnote).foregroundStyle(.red) }
                if !transfer.summary.isEmpty {
                    Text(transfer.summary).monospacedDigit().font(.footnote).foregroundStyle(.secondary)
                }
            }.padding(.vertical, 12)
            Divider()
        }
        ForEach(share.sent.indices, id: \.self) { index in
            VStack(alignment: .leading, spacing: 4) {
                Label(share.attachments[index].name, systemImage: "checkmark.circle").lineLimit(1).truncationMode(.middle)
                Text(share.sent[index].summary).foregroundStyle(.secondary)
            }.font(.footnote).frame(maxWidth: .infinity, alignment: .leading).padding(.vertical, 8)
        }
    }
}

final class ShareViewController: UIViewController {
    private let share = Share()

    override func viewDidLoad() {
        super.viewDidLoad()
        preferredContentSize = CGSize(width: 500, height: 460)
        isModalInPresentation = true
        let host = UIHostingController(rootView: PickerView(share: share))
        addChild(host)
        host.view.frame = view.bounds
        host.view.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(host.view)
        host.didMove(toParent: self)
        if let context = extensionContext { share.begin(context) }
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        if view.window == nil { share.close() }
    }
}
