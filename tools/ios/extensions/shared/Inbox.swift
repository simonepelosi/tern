// The share extension's inbox, in the app group's container. TernShare.appex
// writes each share into it and the app moves the complete ones into its own
// temporary storage (lib/platform/src/ios/inbox.rs):
//
//   Inbox/.<id>/           a share being written, which the app leaves alone
//   Inbox/<id>/<n>/<name>  a complete share: its image n (0, 1, …, the order
//                          the user picked them in) under the name it shows
//   Inbox/<id>/text        its links and text, UTF-8, when it has any
//
// <id> is the share's time in milliseconds since 1970 as 15 digits, a dash
// and a UUID, so names sort by time. A share is renamed from `.<id>` to <id>
// once every file is in it, so the app never sees one half written.
import Foundation
import ImageIO
import UniformTypeIdentifiers

enum Inbox {
	/// What a share failed at.
	enum Failure: Error, Equatable {
		/// The image could not be decoded or encoded as JPEG.
		case transcode
	}

	/// What an attachment without an image is taken as.
	enum Words {
		/// A web link.
		case link
		/// Plain text.
		case text
	}

	/// A loaded attachment, still distinguished from a caption that happens to be a URL.
	typealias Part = (kind: Words, value: String)

	/// The most UTF-8 bytes of links and text one share takes.
	static let textLimit = 1 << 20

	/// The types kept as the provider has them, most preferred first. Others
	/// (HEIC, TIFF, …) are transcoded to JPEG.
	static let kept: [UTType] = [.png, .jpeg, .gif, .webP]

	/// The quality images are transcoded to JPEG at.
	static let quality = 0.9

	/// The inbox of app group `group`; nil when the process has no such
	/// group.
	static func directory(group: String) -> URL? {
		FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group)?
			.appendingPathComponent("Inbox", isDirectory: true)
	}

	/// A new share's id.
	static func id(at date: Date = Date(), uuid: UUID = UUID()) -> String {
		let milliseconds = UInt64(max(0, date.timeIntervalSince1970 * 1000))
		return String(format: "%015llu-%@", milliseconds, uuid.uuidString)
	}

	/// Which of the types an attachment registers (`registeredTypeIdentifiers`,
	/// its best first) to load, and whether it is transcoded to JPEG: a kept
	/// type when there is one (Photos offers public.jpeg beside public.heic),
	/// else the first image type. Nil when it registers no image.
	static func representation(of types: [String]) -> (type: UTType, transcode: Bool)? {
		if let kept = kept.first(where: { types.contains($0.identifier) }) {
			return (kept, false)
		}
		guard let image = types.lazy.compactMap(UTType.init).first(where: { $0.conforms(to: .image) }) else {
			return nil
		}
		return (image, true)
	}

	/// What an attachment registering `types` is taken as when it has no
	/// image: a link before its text. Nil for anything else (a file's own
	/// URL is no link).
	static func words(of types: [String]) -> Words? {
		let types = types.compactMap(UTType.init)
		if types.contains(where: { $0.conforms(to: .url) && !$0.conforms(to: .fileURL) }) {
			return .link
		}
		return types.contains(where: { $0.conforms(to: .plainText) }) ? .text : nil
	}

	/// Keep each selection verbatim and in order. A separate link is redundant
	/// only when a caption already contains that URL, not just a longer one.
	static func joined(_ parts: [Part]) -> String? {
		var captionLinks = Set<Substring>()
		if parts.contains(where: { $0.kind == .link }) {
			for (kind, text) in parts where kind == .text {
				links?.enumerateMatches(in: text, range: NSRange(text.startIndex..., in: text)) { match, _, _ in
					if let match, let range = Range(match.range, in: text) {
						captionLinks.insert(text[range])
					}
				}
			}
		}
		let kept = parts.compactMap { kind, value -> String? in
			if kind == .link && captionLinks.contains(value[...]) { return nil }
			return value.allSatisfy(\.isWhitespace) ? nil : value
		}
		return kept.isEmpty ? nil : kept.joined(separator: "\n")
	}

	private static let links = try? NSDataDetector(types: NSTextCheckingResult.CheckingType.link.rawValue)

	/// The name an image of `type` is shown by: the provider's `suggested`
	/// name without the extension of a known type (IMG_0001.HEIC sent as
	/// JPEG is IMG_0001.jpeg), made safe for one path component, with
	/// `type`'s extension; "Image" when nothing is left.
	static func name(suggested: String?, type: UTType) -> String {
		var base = (suggested ?? "")
			.replacingOccurrences(of: "/", with: "-")
			.replacingOccurrences(of: ":", with: "-")
		let suffix = (base as NSString).pathExtension
		if !suffix.isEmpty, UTType(filenameExtension: suffix)?.isDynamic == false {
			base = (base as NSString).deletingPathExtension
		}
		base = String(
			base.trimmingCharacters(in: .whitespacesAndNewlines.union(.controlCharacters))
				.drop(while: { $0 == "." })
				.prefix(100))
		if base.isEmpty {
			base = "Image"
		}
		return base + "." + (type.preferredFilenameExtension ?? "jpeg")
	}

	/// `names` with each one taken before (ignoring case) numbered: a second
	/// IMG.jpeg is "IMG 2.jpeg", skipping numbered names given later.
	static func unique(_ names: [String]) -> [String] {
		let given = Set(names.map { $0.lowercased() })
		var taken = Set<String>()
		return names.map { name in
			var chosen = name
			if taken.contains(name.lowercased()) {
				let base = (name as NSString).deletingPathExtension
				let suffix = (name as NSString).pathExtension
				var number = 2
				repeat {
					chosen = "\(base) \(number)" + (suffix.isEmpty ? "" : "." + suffix)
					number += 1
				} while taken.contains(chosen.lowercased()) || given.contains(chosen.lowercased())
			}
			taken.insert(chosen.lowercased())
			return chosen
		}
	}

	/// Writes `source`'s first image to `destination` as JPEG, keeping its
	/// metadata (orientation included).
	static func transcode(_ source: CGImageSource, to destination: URL) throws {
		guard CGImageSourceGetCount(source) > 0,
			let output = CGImageDestinationCreateWithURL(
				destination as CFURL, UTType.jpeg.identifier as CFString, 1, nil)
		else { throw Failure.transcode }
		let options = [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary
		CGImageDestinationAddImageFromSource(output, source, 0, options)
		guard CGImageDestinationFinalize(output) else { throw Failure.transcode }
	}

	/// A share being written. Its images may be added from several threads,
	/// in any order; its text from one.
	final class Share {
		let id: String
		private let inbox: URL
		/// `.<id>`, where the files are written.
		private let staging: URL
		private let lock = NSLock()
		/// Each added image's name, by its index.
		private var names: [Int: String] = [:]

		/// Starts share `id` in `inbox`, creating the inbox if needed.
		init(inbox: URL, id: String = Inbox.id()) throws {
			self.id = id
			self.inbox = inbox
			staging = inbox.appendingPathComponent("." + id, isDirectory: true)
			try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
		}

		/// Copies `file` in as image `index`, shown as `name`.
		func add(_ index: Int, copying file: URL, name: String) throws {
			try FileManager.default.copyItem(at: file, to: slot(index, name))
			record(index, name)
		}

		/// Writes `data` in as image `index`, shown as `name`.
		func add(_ index: Int, data: Data, name: String) throws {
			try data.write(to: slot(index, name))
			record(index, name)
		}

		/// Writes `source` in as image `index` transcoded to JPEG, shown as
		/// `name`.
		func add(_ index: Int, transcoding source: CGImageSource, name: String) throws {
			try Inbox.transcode(source, to: slot(index, name))
			record(index, name)
		}

		/// Writes the share's links and text.
		func write(text: String) throws {
			try Data(text.utf8).write(to: staging.appendingPathComponent("text"))
		}

		/// Numbers the names shown twice (`Inbox.unique`) and hands the share
		/// to the app; returns where it is.
		@discardableResult
		func commit() throws -> URL {
			let (indices, given) = lock.withLock {
				let indices = names.keys.sorted()
				return (indices, indices.map { names[$0]! })
			}
			for (index, (old, new)) in zip(indices, zip(given, Inbox.unique(given))) where old != new {
				let dir = staging.appendingPathComponent(String(index), isDirectory: true)
				try FileManager.default.moveItem(
					at: dir.appendingPathComponent(old), to: dir.appendingPathComponent(new))
			}
			let complete = inbox.appendingPathComponent(id, isDirectory: true)
			try FileManager.default.moveItem(at: staging, to: complete)
			return complete
		}

		/// Removes what was written, for a share that is not sent.
		func discard() {
			try? FileManager.default.removeItem(at: staging)
		}

		/// Where image `index` named `name` is written, its directory made.
		private func slot(_ index: Int, _ name: String) throws -> URL {
			let dir = staging.appendingPathComponent(String(index), isDirectory: true)
			try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
			return dir.appendingPathComponent(name)
		}

		private func record(_ index: Int, _ name: String) {
			lock.withLock { names[index] = name }
		}
	}
}
