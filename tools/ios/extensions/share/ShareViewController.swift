// TernShare.appex, the Share Extension that puts Tern in the share sheet for
// images, web links and text. It writes what is shared into the app group's
// inbox (shared/Inbox.swift) and opens tern://share, which brings Tern
// forward; as Tern becomes active it takes the share from the inbox and asks
// which chat it goes to.
//
// Nothing here logs a file's name, a link or any contents.
import ImageIO
import UIKit
import UniformTypeIdentifiers
import os

// Info.plist's NSExtensionPrincipalClass names the Objective-C class, so the
// name is pinned rather than left as <module>.ShareViewController.
@objc(TernShareViewController)
final class ShareViewController: UIViewController {
	private static let log = Logger(
		subsystem: Bundle.main.bundleIdentifier ?? "so.stencil.tern.TernShare", category: "share")
	/// The most images, and the most links and texts, one share takes, as
	/// Info.plist's activation rule.
	private static let limit = 10

	private var started = false
	private let lock = NSLock()
	/// Whether an item could not be read or written.
	private var failed = false
	/// The links and texts read so far, by their place in the share.
	private var words: [Int: Inbox.Part] = [:]

	override func viewDidLoad() {
		super.viewDidLoad()
		view.backgroundColor = .clear
		let spinner = UIActivityIndicatorView(style: .medium)
		spinner.startAnimating()
		let label = UILabel()
		label.text = "Sending to Tern…"
		label.font = .preferredFont(forTextStyle: .subheadline)
		label.adjustsFontForContentSizeCategory = true
		label.textColor = .secondaryLabel
		let row = UIStackView(arrangedSubviews: [spinner, label])
		row.axis = .horizontal
		row.alignment = .center
		row.spacing = 10
		row.translatesAutoresizingMaskIntoConstraints = false
		let card = UIVisualEffectView(effect: UIBlurEffect(style: .systemMaterial))
		card.layer.cornerRadius = 16
		card.layer.cornerCurve = .continuous
		card.clipsToBounds = true
		card.translatesAutoresizingMaskIntoConstraints = false
		card.contentView.addSubview(row)
		view.addSubview(card)
		NSLayoutConstraint.activate([
			row.leadingAnchor.constraint(equalTo: card.contentView.leadingAnchor, constant: 20),
			row.trailingAnchor.constraint(equalTo: card.contentView.trailingAnchor, constant: -20),
			row.topAnchor.constraint(equalTo: card.contentView.topAnchor, constant: 16),
			row.bottomAnchor.constraint(equalTo: card.contentView.bottomAnchor, constant: -16),
			card.centerXAnchor.constraint(equalTo: view.centerXAnchor),
			card.centerYAnchor.constraint(equalTo: view.centerYAnchor),
		])
	}

	override func viewDidAppear(_ animated: Bool) {
		super.viewDidAppear(animated)
		guard !started else { return }
		started = true
		send()
	}

	/// Writes the shared images, links and text into a new share in the
	/// inbox, then hands it to Tern.
	private func send() {
		let attachments = (extensionContext?.inputItems as? [NSExtensionItem] ?? [])
			.flatMap { $0.attachments ?? [] }
		let images = attachments
			.filter { Inbox.representation(of: $0.registeredTypeIdentifiers) != nil }
			.prefix(Self.limit)
		let notes = attachments
			.compactMap { provider -> (NSItemProvider, Inbox.Words)? in
				let types = provider.registeredTypeIdentifiers
				guard Inbox.representation(of: types) == nil, let kind = Inbox.words(of: types) else { return nil }
				return (provider, kind)
			}
			.prefix(Self.limit)
		guard !images.isEmpty || !notes.isEmpty else {
			Self.log.error("the share has no image, link or text")
			return fail("There is nothing here Tern can take.")
		}
		guard let group = Bundle.main.object(forInfoDictionaryKey: "StencilAppGroup") as? String,
			let inbox = Inbox.directory(group: group),
			let share = try? Inbox.Share(inbox: inbox)
		else {
			Self.log.error("cannot write to the app group's inbox")
			return fail("Tern could not save this.")
		}
		let loads = DispatchGroup()
		for (index, (provider, kind)) in notes.enumerated() {
			loads.enter()
			read(provider, as: kind) { [self] text in
				lock.withLock {
					words[index] = text.map { (kind, $0) }
					failed = failed || text == nil
				}
				loads.leave()
			}
		}
		for (index, provider) in images.enumerated() {
			loads.enter()
			load(provider, as: index, into: share) { [self] stored in
				if !stored {
					lock.withLock { failed = true }
				}
				loads.leave()
			}
		}
		loads.notify(queue: .main) { [self] in
			let (failed, words) = lock.withLock { (self.failed, self.words) }
			guard !failed else {
				share.discard()
				return fail("Tern could not read what was shared.")
			}
			let text = Inbox.joined(words.sorted { $0.key < $1.key }.map(\.value))
			guard text != nil || !images.isEmpty else {
				share.discard()
				return fail("There is nothing here Tern can take.")
			}
			guard (text?.utf8.count ?? 0) <= Inbox.textLimit else {
				share.discard()
				return fail("This text is too long to send to Tern.")
			}
			do {
				if let text {
					try share.write(text: text)
				}
				try share.commit()
			} catch {
				Self.log.error("cannot complete the share: \(error.localizedDescription, privacy: .public)")
				share.discard()
				return fail("Tern could not save this.")
			}
			Self.log.info("shared \(images.count) images, \(words.count) links and texts")
			openTern { [self] in
				extensionContext?.completeRequest(returningItems: nil)
			}
		}
	}

	/// Reads `provider`'s link or text; `done` hears it, nil when it cannot
	/// be read.
	private func read(_ provider: NSItemProvider, as kind: Inbox.Words, done: @escaping (String?) -> Void) {
		let finish = { (text: String?, error: Error?) in
			if let error {
				Self.log.error("cannot load a link or text: \(error.localizedDescription, privacy: .public)")
			}
			done(text)
		}
		switch kind {
		case .link:
			_ = provider.loadObject(ofClass: URL.self) { url, error in finish(url?.absoluteString, error) }
		case .text:
			_ = provider.loadObject(ofClass: String.self) { text, error in finish(text, error) }
		}
	}

	/// Stores `provider`'s image as image `index` of `share`; `done` hears
	/// whether it was.
	private func load(
		_ provider: NSItemProvider, as index: Int, into share: Inbox.Share, done: @escaping (Bool) -> Void
	) {
		guard let (type, transcode) = Inbox.representation(of: provider.registeredTypeIdentifiers) else {
			return done(false)
		}
		// The file exists only until the handler returns.
		provider.loadFileRepresentation(forTypeIdentifier: type.identifier) { file, _ in
			if let file {
				return done(Self.store(file as NSURL, provider: provider, type: type, transcode: transcode, as: index, into: share))
			}
			// Some providers register only an object (Markup's edited
			// screenshot: a UIImage), which loadItem hands over.
			provider.loadItem(forTypeIdentifier: type.identifier) { item, error in
				if let error {
					Self.log.error("cannot load an image: \(error.localizedDescription, privacy: .public)")
				}
				done(item.map { Self.store($0, provider: provider, type: type, transcode: transcode, as: index, into: share) } ?? false)
			}
		}
	}

	/// Stores `item` (a file URL, the image's data or a UIImage) as image
	/// `index` of `share`, of `type` as the provider has it.
	private static func store(
		_ item: NSSecureCoding, provider: NSItemProvider, type: UTType, transcode: Bool, as index: Int,
		into share: Inbox.Share
	) -> Bool {
		do {
			switch item {
			case let url as URL:
				let name = Inbox.name(
					suggested: provider.suggestedName ?? url.lastPathComponent, type: transcode ? .jpeg : type)
				if transcode {
					guard let source = CGImageSourceCreateWithURL(url as CFURL, nil) else { throw Inbox.Failure.transcode }
					try share.add(index, transcoding: source, name: name)
				} else {
					try share.add(index, copying: url, name: name)
				}
			case let data as Data:
				let name = Inbox.name(suggested: provider.suggestedName, type: transcode ? .jpeg : type)
				if transcode {
					guard let source = CGImageSourceCreateWithData(data as CFData, nil) else { throw Inbox.Failure.transcode }
					try share.add(index, transcoding: source, name: name)
				} else {
					try share.add(index, data: data, name: name)
				}
			case let image as UIImage:
				guard let data = image.jpegData(compressionQuality: Inbox.quality) else { throw Inbox.Failure.transcode }
				try share.add(index, data: data, name: Inbox.name(suggested: provider.suggestedName, type: .jpeg))
			default:
				log.error("an image arrived as \(String(describing: Swift.type(of: item)), privacy: .public)")
				return false
			}
			return true
		} catch {
			log.error("cannot store an image: \(error.localizedDescription, privacy: .public)")
			return false
		}
	}

	/// Opens tern://share, then calls `done`. Extensions may not call
	/// UIApplication's open(_:options:completionHandler:), which the compiler
	/// enforces (-application-extension); the application at the end of the
	/// responder chain still opens URLs, so it is called through the runtime.
	private func openTern(then done: @escaping () -> Void) {
		typealias Open = @convention(c) (
			AnyObject, Selector, NSURL, NSDictionary, (@convention(block) (Bool) -> Void)?
		) -> Void
		let selector = NSSelectorFromString("openURL:options:completionHandler:")
		var responder: UIResponder? = self
		while let current = responder {
			if let application = current as? UIApplication, application.responds(to: selector) {
				let open = unsafeBitCast(application.method(for: selector), to: Open.self)
				open(application, selector, NSURL(string: "tern://share")!, NSDictionary()) { opened in
					if !opened {
						Self.log.error("cannot open Tern")
					}
					DispatchQueue.main.async(execute: done)
				}
				return
			}
			responder = current.next
		}
		Self.log.error("no application in the responder chain to open Tern with")
		done()
	}

	/// Cancels the share, telling the user `message`.
	private func fail(_ message: String) {
		let error = NSError(
			domain: Bundle.main.bundleIdentifier ?? "so.stencil.tern.TernShare", code: 1,
			userInfo: [NSLocalizedDescriptionKey: message])
		extensionContext?.cancelRequest(withError: error)
	}
}
