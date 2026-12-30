import AppKit
import OSLog

private let shareLog = Logger(subsystem: "dev.parcel.transfer.share", category: "handoff")

@objc(ParcelShareController)
final class ShareViewController: NSViewController {
    private let titleLabel = NSTextField(labelWithString: "Opening Parcel…")
    private let detail = NSTextField(labelWithString: "Choose a device in Parcel.")
    private lazy var cancel = NSButton(title: "Cancel", target: self, action: #selector(cancelShare))
    private var work: Task<Void, Never>?

    override func loadView() {
        let icon = NSImageView()
        icon.image = Bundle.main.url(forResource: "icon", withExtension: "icns").flatMap { NSImage(contentsOf: $0) }
        icon.imageScaling = .scaleProportionallyUpOrDown
        titleLabel.font = .systemFont(ofSize: 14, weight: .semibold)
        detail.textColor = .secondaryLabelColor
        detail.font = .systemFont(ofSize: 12)
        cancel.keyEquivalent = "\u{1b}"
        let labels = NSStackView(views: [titleLabel, detail])
        labels.orientation = .vertical
        labels.alignment = .leading
        labels.spacing = 3
        let row = NSStackView(views: [icon, labels, cancel])
        row.spacing = 14
        row.edgeInsets = NSEdgeInsets(top: 20, left: 20, bottom: 20, right: 20)
        row.alignment = .centerY
        NSLayoutConstraint.activate([
            icon.widthAnchor.constraint(equalToConstant: 44),
            icon.heightAnchor.constraint(equalToConstant: 44),
            labels.widthAnchor.constraint(equalToConstant: 210),
        ])
        preferredContentSize = row.fittingSize
        view = row
    }

    override func viewDidAppear() {
        super.viewDidAppear()
        guard work == nil, let context = extensionContext else { return }
        work = Task {
            do {
                let items = context.inputItems.compactMap { $0 as? NSExtensionItem }
                let count = items.reduce(0) { $0 + max(1, $1.attachments?.count ?? 0) }
                guard (1...16).contains(count) else {
                    showError("Choose up to 16 items.")
                    return
                }
                let files = try ShareFiles()
                var selection = [ShareFiles.Item]()
                var delivered = false
                defer { files.finish(selection, delivered: delivered) }
                for item in items {
                    if let providers = item.attachments, !providers.isEmpty {
                        for provider in providers {
                            try Task.checkCancellation()
                            if count > 1 { titleLabel.stringValue = "Preparing item \(selection.count + 1) of \(count)…" }
                            selection.append(try await files.resolve(provider))
                        }
                    } else if let text = item.attributedContentText?.string, !text.isEmpty {
                        selection.append(try files.text(text))
                    } else {
                        throw CocoaError(.fileReadUnknown)
                    }
                }
                try Task.checkCancellation()
                let app = Bundle.main.bundleURL.deletingLastPathComponent()
                    .deletingLastPathComponent().deletingLastPathComponent()
                guard app.pathExtension == "app" else {
                    throw CocoaError(.fileNoSuchFile)
                }
                titleLabel.stringValue = "Opening Parcel…"
                cancel.isEnabled = false
                let options = NSWorkspace.OpenConfiguration()
                options.addsToRecentItems = false
                options.allowsRunningApplicationSubstitution = false
                _ = try await NSWorkspace.shared.open(selection.map(\.url), withApplicationAt: app, configuration: options)
                delivered = true
                context.completeRequest(returningItems: nil, completionHandler: nil)
            } catch {
                shareLog.error("Parcel handoff error \((error as NSError).domain, privacy: .public) \((error as NSError).code)")
                if !Task.isCancelled { showError("Select a local file or folder.") }
            }
        }
    }

    private func showError(_ message: String) {
        titleLabel.stringValue = "Couldn’t share with Parcel"
        detail.stringValue = message
        cancel.isEnabled = true
        cancel.title = "Close"
    }

    @objc private func cancelShare() {
        work?.cancel()
        extensionContext?.cancelRequest(withError: CocoaError(.userCancelled))
    }
}
