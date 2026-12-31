// Host-side test of what TernNotify.appex does with a pushed payload, and of
// what TernActivity.appex shows for a content state (the state its sealed
// text carries, never the clear members beside it) and how it cuts what does
// not fit, run by tools/ios/test-extensions.sh on macOS against the
// known-answer vectors the host's sealer is tested with (sealed-v1.json, a
// notification's; activity-v1.json, a Live Activity's content state).
//
//   extensions-test tools/ios/extensions/tests/sealed-v1.json tools/ios/extensions/tests/activity-v1.json
import CryptoKit
import Foundation
import ImageIO
import UniformTypeIdentifiers

struct Vector: Decodable {
	let key_hex: String
	let grant: String
	let id: String
	let kind: String
	let aad_hex: String
	let plaintext: String
	let sealed: String
	let tampered_kind: String
}

/// activity-v1.json: a content state whose clear members disagree with what
/// its sealed text says.
struct ActivityVector: Decodable {
	let key_hex: String
	let grant: String
	let id: String
	let kind: String
	let aad_hex: String
	let plaintext: String
	let sealed: String
	let content_state: TernActivityState
}

var failures = 0

func check(_ holds: Bool, _ what: String) {
	print(holds ? "ok    \(what)" : "FAIL  \(what)")
	if !holds {
		failures += 1
	}
}

func hex(_ text: String) -> Data {
	var bytes = Data()
	var rest = Substring(text)
	while let byte = UInt8(rest.prefix(2), radix: 16) {
		bytes.append(byte)
		rest = rest.dropFirst(2)
	}
	return bytes
}

func base64URL(_ data: Data) -> String {
	data.base64EncodedString()
		.replacingOccurrences(of: "+", with: "-")
		.replacingOccurrences(of: "/", with: "_")
		.replacingOccurrences(of: "=", with: "")
}

/// Why `sealed` does not open, or nil when it does.
func failure(_ sealed: String, key: Data, grant: String, id: String, kind: String) -> Sealed.Failure? {
	do {
		_ = try Sealed.open(sealed, key: key, grant: grant, id: id, kind: kind)
		return nil
	} catch {
		return error
	}
}

/// Seals `plaintext` as a host does.
func seal(_ plaintext: String, key: Data, grant: String, id: String, kind: String) -> String {
	let box = try! AES.GCM.seal(
		Data(plaintext.utf8), using: SymmetricKey(data: key),
		authenticating: Sealed.aad(grant: grant, id: id, kind: kind))
	return base64URL(box.combined!)
}

/// The `userInfo` of the alert the gateway sends for a sealed payload.
func alert(v: Int = 1, grant: String, id: String, kind: String, sealed: String) -> [AnyHashable: Any] {
	let payload = """
		{"aps":{"alert":{"title":"Tern","body":"An agent needs you"},"mutable-content":1,\
		"sound":"default","thread-id":"\(grant)"},\
		"tern":{"v":\(v),"grant":"\(grant)","id":"\(id)","kind":"\(kind)","sealed":"\(sealed)"}}
		"""
	return try! JSONSerialization.jsonObject(with: Data(payload.utf8)) as! [AnyHashable: Any]
}

/// What the extension shows for `userInfo`, or why it shows the fallback.
func shown(_ userInfo: [AnyHashable: Any], keys: [String: PushKey], ledger: inout SeqLedger)
	-> Result<Notice, Refusal>
{
	do {
		return .success(try NotificationService.notice(for: userInfo, keys: keys, ledger: &ledger))
	} catch {
		return .failure(error)
	}
}

guard CommandLine.arguments.count == 3,
	let file = FileManager.default.contents(atPath: CommandLine.arguments[1]),
	let vector = try? JSONDecoder().decode(Vector.self, from: file),
	let activityFile = FileManager.default.contents(atPath: CommandLine.arguments[2]),
	let live = try? JSONDecoder().decode(ActivityVector.self, from: activityFile)
else {
	print("usage: extensions-test sealed-v1.json activity-v1.json")
	exit(2)
}
let key = hex(vector.key_hex)
let (grant, id, kind) = (vector.grant, vector.id, vector.kind)

// The sealed format.
check(Sealed.aad(grant: grant, id: id, kind: kind) == hex(vector.aad_hex), "the associated data is the vector's")
check(
	(try? Sealed.open(vector.sealed, key: key, grant: grant, id: id, kind: kind)) == Data(vector.plaintext.utf8),
	"the vector opens to its plaintext")
check(
	failure(vector.sealed, key: key, grant: grant, id: id, kind: vector.tampered_kind) == .forged,
	"another kind does not open")
check(failure(vector.sealed, key: key, grant: grant + "x", id: id, kind: kind) == .forged, "another grant does not open")
check(failure(vector.sealed, key: key, grant: grant, id: id + "3", kind: kind) == .forged, "another id does not open")
for cut in [1, 2, 3, 4, 22, 23] {
	check(
		failure(String(vector.sealed.dropLast(cut)), key: key, grant: grant, id: id, kind: kind) != nil,
		"a payload \(cut) characters short does not open")
}
check(
	failure(String(vector.sealed.prefix(37)), key: key, grant: grant, id: id, kind: kind) == .malformed,
	"a payload shorter than a nonce and a tag is malformed")
check(failure("", key: key, grant: grant, id: id, kind: kind) == .malformed, "an empty payload is malformed")
check(
	failure(vector.sealed + "=", key: key, grant: grant, id: id, kind: kind) == .malformed,
	"a padded payload is malformed")
var other = key
other[31] ^= 1
check(failure(vector.sealed, key: other, grant: grant, id: id, kind: kind) == .forged, "another key does not open")
check(failure(vector.sealed, key: key.dropLast(), grant: grant, id: id, kind: kind) == .key, "a 31-byte key is refused")

// The key store's value, as the app writes it.
let stored = """
	{"v":1,"keys":[{"grant":"\(grant)","key":"\(base64URL(key))","host":"devbox (work)"},\
	{"grant":"short","key":"\(base64URL(key.dropLast()))","host":"h"},\
	{"grant":"padded","key":"\(key.base64EncodedString())","host":"h"}]}
	"""
let keys = KeyStore.decode(Data(stored.utf8))
check(keys == [grant: PushKey(key: key, host: "devbox (work)")], "the key store lists the 32-byte base64url keys by grant")
check(
	KeyStore.decode(Data(stored.replacingOccurrences(of: "\"v\":1", with: "\"v\":2").utf8)).isEmpty,
	"a key store of another version has no keys")
check(KeyStore.decode(Data()).isEmpty, "an empty key store has no keys")

// What the extension shows.
var ledger = SeqLedger()
let userInfo = alert(grant: grant, id: id, kind: kind, sealed: vector.sealed)
check(
	shown(userInfo, keys: keys, ledger: &ledger)
		== .success(
			Notice(
				title: "omp · stencil", subtitle: "devbox (work)",
				body: "Waiting for you: Allow edit to src/main.rs?", thread: grant)),
	"the vector shows its title and body under the host's label")
check(shown(userInfo, keys: keys, ledger: &ledger) == .failure(.stale), "the same payload again is stale")
check(
	shown(alert(grant: grant, id: id, kind: vector.tampered_kind, sealed: vector.sealed), keys: keys, ledger: &ledger)
		== .failure(.sealed(.forged)),
	"a payload relabeled as another kind shows the fallback")
check(
	shown(alert(v: 2, grant: grant, id: id, kind: kind, sealed: vector.sealed), keys: keys, ledger: &ledger)
		== .failure(.foreign),
	"an envelope of another version shows the fallback")
check(shown(userInfo, keys: [:], ledger: &ledger) == .failure(.noKey), "a grant without a key shows the fallback")

func plain(v: Int = 1, seq: UInt64, subtitle: String? = nil) -> String {
	let subtitle = subtitle.map { "\"subtitle\":\"\($0)\"," } ?? ""
	return "{\"v\":\(v),\"seq\":\(seq),\"at\":1794330000,\"host\":\"devbox\",\"pane\":12,\"title\":\"t\",\(subtitle)\"body\":\"b\",\"actions\":[]}"
}
func push(_ plaintext: String, id: String = id, kind: String = "finished") -> [AnyHashable: Any] {
	alert(grant: grant, id: id, kind: kind, sealed: seal(plaintext, key: key, grant: grant, id: id, kind: kind))
}
check(shown(push(plain(seq: 6)), keys: keys, ledger: &ledger) == .failure(.stale), "an older payload for the id is stale")
check(
	shown(push(plain(seq: 8, subtitle: "from the host")), keys: keys, ledger: &ledger)
		== .success(Notice(title: "t", subtitle: "devbox (work)", body: "b", thread: grant)),
	"a newer payload shows under the stored label, whatever subtitle it carries")
check(
	shown(push(plain(seq: 3), id: grant + ".pane-13"), keys: keys, ledger: &ledger)
		== .success(Notice(title: "t", subtitle: "devbox (work)", body: "b", thread: grant)),
	"another id's lower seq shows")
check(
	shown(push(plain(v: 2, seq: 10)), keys: keys, ledger: &ledger) == .failure(.sealed(.plaintext)),
	"a plaintext of another version shows the fallback")
check(
	shown(push("not json"), keys: keys, ledger: &ledger) == .failure(.sealed(.plaintext)),
	"a plaintext that is not the JSON shows the fallback")
check(shown(push(plain(seq: 10)), keys: keys, ledger: &ledger) != .failure(.stale), "a refused payload was not recorded as shown")

// Ids belong to their grant.
check(Sealed.owns(grant: grant, id: id), "a grant owns its panes' ids")
check(Sealed.owns(grant: grant, id: grant + ".pane-0"), "pane 0 included")
let strays = [
	"", "pane:12", "pane-12", ".pane-12", grant, grant + ".pane-", grant + ".pane-12 ", grant + ".pane-1x",
	grant + ".pane--1", grant + ".pane-١٢", grant + ":pane-12", grant + "x.pane-12", "x" + grant + ".pane-12",
	"ICEiIyQlJicoKSorLC0uLw.pane-12",
]
for stray in strays {
	check(!Sealed.owns(grant: grant, id: stray), "a grant does not own the id \"\(stray)\"")
}
check(!Sealed.owns(grant: "", id: ".pane-12"), "an empty grant owns nothing")
let before = ledger
for stray in ["pane:12", "ICEiIyQlJicoKSorLC0uLw.pane-12", grant + ".pane-12x"] {
	check(
		shown(push(plain(seq: 50), id: stray, kind: "needs-you"), keys: keys, ledger: &ledger) == .failure(.strayID),
		"a payload sealed for the id \"\(stray)\" shows the fallback")
}
check(ledger == before, "a payload for a stray id is not recorded as shown")
check(
	shown(push(plain(seq: 60), kind: "clear"), keys: keys, ledger: &ledger) == .failure(.withdrawal),
	"a clear that arrives as an alert shows the fallback")
check(ledger == before, "a clear is not recorded as shown")

// The ledger.
var seqs = SeqLedger()
check(seqs.admit(grant: "a", id: "p", seq: 0), "a first payload with seq 0 is admitted")
check(!seqs.admit(grant: "a", id: "p", seq: 0), "the same seq is not admitted twice")
check(seqs.admit(grant: "b", id: "p", seq: 0), "grants do not share ids")
check(seqs.admit(grant: "a", id: "p", seq: UInt64.max - 1), "a seq above Int64's range is admitted")
let restored = try! JSONDecoder().decode(SeqLedger.self, from: JSONEncoder().encode(seqs))
check(restored == seqs, "the ledger survives storing")
seqs = restored
check(!seqs.admit(grant: "a", id: "p", seq: UInt64.max - 1), "a restored ledger remembers what was shown")
check(seqs.admit(grant: "a", id: "p", seq: UInt64.max), "and admits the next seq")
seqs.retain(grants: ["b"])
check(seqs.admit(grant: "a", id: "p", seq: 1), "a grant that was dropped starts over")
check(!seqs.admit(grant: "b", id: "p", seq: 0), "a grant that was kept does not")

var full = SeqLedger()
for pane in 1...UInt64(SeqLedger.capacity + 2) {
	_ = full.admit(grant: "g", id: "pane-\(pane)", seq: pane * 10)
}
check(full.grants["g"]?.shown.count == SeqLedger.capacity, "a grant remembers at most \(SeqLedger.capacity) ids")
check(!full.admit(grant: "g", id: "pane-1", seq: 10), "a forgotten id's payload is not shown again")
check(!full.admit(grant: "g", id: "pane-new", seq: 20), "an unknown id at the floor is not admitted")
check(full.admit(grant: "g", id: "pane-new", seq: 21), "an unknown id above the floor is")
check(!full.admit(grant: "g", id: "pane-3", seq: 30), "a remembered id keeps its own seq")

// The Live Activity: its content state's text is sealed under
// `<grant>.activity` and kind `activity`, and carries the state.
let liveKey = hex(live.key_hex)
/// A moment at which the vector's approval can still be answered.
let during = Date(timeIntervalSince1970: 1_794_330_100)
check(Sealed.aad(grant: live.grant, id: live.id, kind: live.kind) == hex(live.aad_hex), "the activity's associated data is the vector's")
check(
	(try? Sealed.open(live.sealed, key: liveKey, grant: live.grant, id: live.id, kind: live.kind)) == Data(live.plaintext.utf8),
	"the activity vector opens to its plaintext")
check(
	live.content_state.phase == .working && live.content_state.working == 9 && live.content_state.waiting == 0,
	"the vector's clear members say working, 9 and 0")

/// What the activity shows for `state`.
func scene(
	_ state: TernActivityState, grant: String = live.grant, key: Data? = liveKey, label: String = "devbox (work)",
	at now: Date = during, stale: Bool = false
) -> ActivityScene {
	ActivityScene(
		state: state, grant: grant, isStale: stale, key: key.map { PushKey(key: $0, host: label) }, now: now)
}
let shownScene = scene(live.content_state)
check(
	shownScene.isOpen && shownScene.phase == .waiting && shownScene.working == 1 && shownScene.waiting == 1,
	"a view shows the sealed state (waiting, 1 working, 1 waiting), not the clear one")
check(
	shownScene.since == Date(timeIntervalSince1970: 1_794_330_000) && shownScene.timer == shownScene.since
		&& shownScene.lastSeen == Date(timeIntervalSince1970: 1_794_330_042),
	"its timer and its last seen are the sealed ones")
check(
	shownScene.label == "omp · api" && shownScene.message == "Allow edit to src/main.rs?",
	"it shows the text's label and message")
check(
	shownScene.host == "devbox (work)" && shownScene.spoken.contains("devbox (work)"),
	"the host shown and spoken is the key store's label")
check(shownScene.ask?.id == "q7Jm2xVt0c9RkLwP" && shownScene.ask?.scopes == false, "and offers the approval")
check(shownScene.status == "1 waiting" && shownScene.alsoWorking == "1 working", "its status counts the sealed agents")
check(
	scene(live.content_state, at: Date(timeIntervalSince1970: 1_794_330_600)).ask == nil,
	"an approval whose time has passed is not offered")
check(scene(live.content_state, stale: true).timer == nil, "a stale view counts no time")
check(
	TernActivityText.open(sealed: live.sealed, grant: live.grant, key: liveKey)?.seq == 1_794_330_042_000,
	"order comes from the sealed seq")

/// Whether `scene` is the fallback for the vector's clear members: their
/// sentence and nothing the text would have said.
func isFallback(_ scene: ActivityScene) -> Bool {
	!scene.isOpen && scene.phase == .working && scene.working == 9 && scene.waiting == 0
		&& scene.message == "9 agents working" && scene.ask == nil && scene.timer == nil && scene.since == nil
		&& scene.lastSeen == nil && scene.host == nil && scene.label == nil && scene.alsoWorking == nil
}
var tampered = live.content_state
tampered.sealed = String(live.sealed.dropLast(1)) + (live.sealed.hasSuffix("A") ? "B" : "A")
check(isFallback(scene(tampered)), "a tampered text falls back to the clear members, with no ask and no timer")
check(isFallback(scene(live.content_state, grant: live.grant + "x")), "another grant's text falls back")
check(isFallback(scene(live.content_state, key: Data(repeating: 0xff, count: 32))), "another key falls back")
check(isFallback(scene(live.content_state, key: nil)), "a grant without a key falls back")
var notification = live.content_state
notification.sealed = vector.sealed
check(isFallback(scene(notification)), "a notification's payload is not an activity's text")

/// A content state as a host makes it: the text and the state sealed, the
/// state repeated in the clear unless `clear` says otherwise.
func state(
	_ phase: String, working: Int = 1, waiting: Int = 1, ask: Bool = false, text: String = "\"host\":\"devbox\",",
	state: String? = nil, clear: String? = nil
) -> TernActivityState {
	let ask = ask ? "\"ask\":{\"id\":\"a1\",\"scopes\":true,\"expires\":1794330600}," : ""
	let sealedState = state ?? "\"state\":\"\(phase)\",\"working\":\(working),\"waiting\":\(waiting),\"since\":1794330000,\"at\":1794330042,\"seq\":7"
	let plaintext = "{\"v\":1,\(text)\(ask)\(sealedState)}"
	return TernActivityState(
		state: clear ?? phase, working: working, waiting: waiting, since: 1_794_330_000, seq: 7,
		sealed: seal(plaintext, key: liveKey, grant: live.grant, id: live.id, kind: live.kind), at: 1_794_330_042)
}
let asking = scene(state("waiting", ask: true))
check(asking.ask?.id == "a1" && asking.ask?.scopes == true, "a waiting state's approval is offered, with its scopes")
for phase in ["working", "finished", "failed", "paused"] {
	let other = scene(state(phase, ask: true, clear: "waiting"))
	check(
		other.isOpen && other.ask == nil && other.phase == TernActivityPhase(named: phase),
		"a text whose sealed state is \(phase) offers no buttons, even with an ask and a clear state of waiting")
}
let bare = scene(state("working", working: 2, waiting: 0))
check(
	bare.isOpen && bare.label == nil && bare.message == "Working" && bare.ask == nil && bare.status == "2 working",
	"a text without label, message or ask shows the phase in words")
check(
	scene(state("waiting", state: "\"state\":\"waiting\",\"working\":1,\"waiting\":1,\"since\":1794330000,\"seq\":7")).lastSeen == nil,
	"a text without `at` opens, with no last seen")
check(
	scene(state("waiting", ask: true, text: "\"host\":\"devbox\",\"future\":[1,2],")).ask != nil,
	"members a reader does not know are ignored")
check(!scene(state("waiting", ask: true, state: "\"seq\":7")).isOpen, "a text without the state does not open")
check(!scene(state("waiting", ask: true, text: "")).isOpen, "a text without a host does not open")
let pushed = scene(state("waiting", text: "\"host\":\"studio\",\"label\":\"omp · api\","), label: "devbox")
check(
	pushed.isOpen && pushed.host == "devbox" && !pushed.spoken.contains("studio"),
	"a text saying host studio under a key stored as devbox presents devbox")
check(
	scene(state("waiting", text: "\"host\":\"studio\","), label: "").host == nil,
	"a key stored without a label shows no host, never the text's")
for badVersion in [0, 3, 99] {
	let unknownVersion = TernActivityState(
		state: "waiting", working: 0, waiting: 2, since: 0, seq: 1,
		sealed: seal(
			"{\"v\":\(badVersion),\"host\":\"devbox\",\"state\":\"waiting\",\"working\":0,\"waiting\":2,\"since\":0,\"seq\":1}",
			key: liveKey, grant: live.grant, id: live.id, kind: live.kind))
	let foreign = scene(unknownVersion)
	check(
		!foreign.isOpen && foreign.message == "2 agents need you" && foreign.ask == nil,
		"a text of unknown version \(badVersion) falls back to the clear sentence")
}

// Live Activity v2: multi-agent working, structured questions, display-only
// asks, finished-turn receipts and formatters.
func sealV2(_ plaintext: String, state: String, working: Int = 1, waiting: Int = 0) -> TernActivityState {
	TernActivityState(
		state: state, working: working, waiting: waiting, since: 1_794_330_000, seq: 42,
		sealed: seal(plaintext, key: liveKey, grant: live.grant, id: live.id, kind: live.kind), at: 1_794_330_042)
}

let v2WorkingJSON = """
	{"v":2,"host":"studio","label":"omp · stencil","title":"Migrating Live Activities to v2",\
	"message":"Editing views","state":"working","working":3,"waiting":0,\
	"since":1794330000,"at":1794330042,"seq":42,\
	"agents":[\
	{"app":"omp","vendor":"anthropic","model":"Opus 4.5","state":"working","since":1794330000,"step":"editing store.rs","progress":60,"tokens":182400,"subs":2},\
	{"app":"codex","vendor":"openai","model":"GPT-5","state":"working","since":1794330010,"step":"running tests","progress":40,"tokens":64000,"subs":1},\
	{"app":"omp","vendor":"anthropic","model":"Haiku 4.5","state":"finished","since":1794330020,"step":"indexed symbols","progress":100,"tokens":21400,"subs":0}]}
	"""
let v2Working = scene(sealV2(v2WorkingJSON, state: "working", working: 3, waiting: 0))
check(v2Working.isOpen && v2Working.phase == .working, "v2 working multi-agent text opens")
check(v2Working.headline == "Migrating Live Activities to v2", "v2 working headline prefers title over message")
check(v2Working.agents.count == 3, "v2 working decodes all 3 agents")
check(
	v2Working.lead?.vendor == "anthropic" && v2Working.lead?.model == "Opus 4.5"
		&& v2Working.lead?.step == "editing store.rs" && v2Working.lead?.progress == 60
		&& v2Working.lead?.tokens == 182_400 && v2Working.lead?.subs == 2,
	"v2 lead agent fields decode cleanly")
check(v2Working.totalSubagents == 3, "totalSubagents sums subs across all agents")
check(v2Working.totalTokens == 267_800, "totalTokens sums tokens across all agents")
check(v2Working.leadProgress == 0.5, "leadProgress averages working agents' progress (60 and 40 -> 0.5)")
check(v2Working.spoken.contains("Opus 4.5") && v2Working.spoken.contains("Migrating Live Activities to v2"),
	"v2 working VoiceOver includes headline and models")

let v2QuestionJSON = """
	{"v":2,"host":"studio","label":"omp · api","message":"Waiting for input",\
	"state":"waiting","working":1,"waiting":1,"since":1794330000,"at":1794330042,"seq":43,\
	"agents":[{"app":"omp","vendor":"anthropic","model":"Opus 4.5","state":"waiting","since":1794330000,"tokens":91000}],\
	"ask":{"id":"ask-db","kind":"question","text":"Which database should sessions use?",\
	"short":"Which DB?","detail":"SQLite keeps one file; Postgres scales out",\
	"scopes":false,"options":["SQLite","Postgres"],"expires":1794330600}}
	"""
let v2Question = scene(sealV2(v2QuestionJSON, state: "waiting", working: 1, waiting: 1))
check(v2Question.isOpen && v2Question.phase == .waiting, "v2 waiting question opens")
check(v2Question.headline == "Which database should sessions use?", "v2 waiting headline prefers ask.text")
check(v2Question.questionShort == "Which DB?", "v2 questionShort uses ask.short")
check(v2Question.questionDetail == "SQLite keeps one file; Postgres scales out", "v2 questionDetail uses ask.detail")
check(
	v2Question.ask?.id == "ask-db" && v2Question.ask?.kind == .question
		&& v2Question.ask?.options == ["SQLite", "Postgres"],
	"v2 question ask is answerable with kind and options")
let v2QuestionExpired = scene(
	sealV2(v2QuestionJSON, state: "waiting", working: 1, waiting: 1),
	at: Date(timeIntervalSince1970: 1_794_330_600))
check(
	v2QuestionExpired.ask == nil && v2QuestionExpired.prompt?.text == "Which database should sessions use?"
		&& v2QuestionExpired.headline == "Which database should sessions use?",
	"an expired v2 ask hides buttons while keeping prompt text for display")

let v2DisplayOnlyJSON = """
	{"v":2,"host":"studio","label":"omp · api","message":"Waiting",\
	"state":"waiting","working":0,"waiting":1,"since":1794330000,"at":1794330042,"seq":44,\
	"ask":{"kind":"question","text":"Review migration plan in terminal","short":"Review?","expires":1794330600}}
	"""
let v2DisplayOnly = scene(sealV2(v2DisplayOnlyJSON, state: "waiting", working: 0, waiting: 1))
check(
	v2DisplayOnly.isOpen && v2DisplayOnly.ask == nil
		&& v2DisplayOnly.prompt?.text == "Review migration plan in terminal"
		&& v2DisplayOnly.headline == "Review migration plan in terminal"
		&& v2DisplayOnly.questionShort == "Review?",
	"a v2 ask without an id is display-only and not answerable")

let v2EmptyIDJSON = """
	{"v":2,"host":"studio","state":"waiting","working":0,"waiting":1,"since":1794330000,"seq":45,\
	"ask":{"id":"","kind":"permission","text":"Confirm","expires":1794330600}}
	"""
check(
	scene(sealV2(v2EmptyIDJSON, state: "waiting", working: 0, waiting: 1)).ask == nil,
	"a v2 ask with an empty id is not answerable")

let v2DoneJSON = """
	{"v":2,"host":"studio","label":"omp · stencil","title":"Live Activity v2 upgrade",\
	"message":"Finished turn","state":"finished","working":0,"waiting":0,\
	"since":1794330000,"at":1794330843,"seq":46,\
	"agents":[{"app":"omp","vendor":"anthropic","model":"Opus 4.5","state":"finished","since":1794330000}],\
	"done":{"added":142,"removed":38,"files":9,"duration_s":843,"tokens":1200000,"cents":84}}
	"""
let v2Done = scene(sealV2(v2DoneJSON, state: "finished", working: 0, waiting: 0))
check(v2Done.isOpen && v2Done.phase == .finished && v2Done.headline == "Live Activity v2 upgrade", "v2 finished opens with title")
check(
	v2Done.done?.added == 142 && v2Done.done?.removed == 38 && v2Done.done?.files == 9
		&& v2Done.done?.durationS == 843 && v2Done.done?.tokens == 1_200_000 && v2Done.done?.cents == 84
		&& v2Done.done?.hasMetrics == true,
	"v2 finished decodes all receipt metrics")
check(v2Done.spoken.contains("+142 -38") && v2Done.spoken.contains("$0.84"), "v2 finished VoiceOver includes receipt")

check(
	ActivityScene.formatTokens(950) == "950"
		&& ActivityScene.formatTokens(21_400) == "21k"
		&& ActivityScene.formatTokens(182_400) == "182k"
		&& ActivityScene.formatTokens(1_240_000) == "1.2M",
	"formatTokens formats raw, k and M counts")
check(
	ActivityScene.formatDuration(42) == "42s"
		&& ActivityScene.formatDuration(843) == "14m 03s"
		&& ActivityScene.formatDuration(3_725) == "1h 02m",
	"formatDuration formats seconds, minutes and hours")
check(
	ActivityScene.formatCost(cents: 84) == "$0.84"
		&& ActivityScene.formatCost(cents: 1_250) == "$12.50",
	"formatCost formats cents as USD")

// Cutting after a whole word.
check(collapsed(" a  b\n\tc ") == "a b c", "runs of spaces and line breaks collapse to one space")
check(
	wordCuts("claude · stencil-monorepo (feature/live-activity)") == ["claude · stencil-monorepo…", "claude…"],
	"cuts end after a whole word, longest first, never on a bare separator")
check(wordCuts("aa bb cc dd", longest: 6) == ["aa bb…", "aa…"], "cuts longer than asked are left out")
check(wordCuts("one-long-word").isEmpty && wordCuts("").isEmpty, "one word, or none, has no cut")

// The share extension's inbox.
let early = Inbox.id(at: Date(timeIntervalSince1970: 999_999_999.999))
let later = Inbox.id(at: Date(timeIntervalSince1970: 1_794_330_000))
check(
	early.hasPrefix("000999999999999-") && UUID(uuidString: String(early.dropFirst(16))) != nil,
	"a share's id is its milliseconds as 15 digits, a dash and a UUID")
check(early < later, "share ids sort by time")
check(Inbox.id() != Inbox.id(), "shares made at once have their own ids")

func picked(_ types: [String]) -> String? {
	Inbox.representation(of: types).map { "\($0.type.identifier)\($0.transcode ? " → jpeg" : "")" }
}
check(picked(["public.heic", "public.jpeg"]) == "public.jpeg", "a photo offered as HEIC and JPEG is taken as JPEG")
check(picked(["public.jpeg", "public.png"]) == "public.png", "PNG is preferred to JPEG")
check(picked(["com.compuserve.gif"]) == "com.compuserve.gif", "a GIF is kept")
check(picked(["org.webmproject.webp"]) == "org.webmproject.webp", "a WebP is kept")
check(picked(["public.heic"]) == "public.heic → jpeg", "a HEIC alone is transcoded")
check(picked(["public.url", "public.tiff"]) == "public.tiff → jpeg", "the first image type is taken")
check(picked(["com.adobe.pdf", "public.url"]) == nil, "an attachment without an image is passed over")

check(Inbox.words(of: ["public.url"]) == .link, "a web link is a link")
check(Inbox.words(of: ["public.plain-text", "public.url"]) == .link, "a link beside its text is a link")
check(Inbox.words(of: ["public.utf8-plain-text"]) == .text, "plain text in an encoding is text")
check(Inbox.words(of: ["public.file-url"]) == nil, "a file's own URL is no link")
check(Inbox.words(of: ["com.adobe.pdf"]) == nil, "a document is neither link nor text")
check(
	Inbox.joined([(.text, "A post"), (.link, "https://x.com/a/1")]) == "A post\nhttps://x.com/a/1",
	"text and its link are a line each")
check(
	Inbox.joined([(.link, "https://x.com/a/1"), (.text, "Look: https://x.com/a/1.")]) == "Look: https://x.com/a/1.",
	"a link the text holds already is left out")
check(
	Inbox.joined([(.text, "Look: https://x.com/a/10"), (.link, "https://x.com/a/1")])
		== "Look: https://x.com/a/10\nhttps://x.com/a/1",
	"a link that only starts another URL is kept")
check(
	Inbox.joined([(.text, "return"), (.text, "return value"), (.text, "return")]) == "return\nreturn value\nreturn",
	"overlapping and repeated text selections keep their places")
check(
	Inbox.joined([(.text, "https://x.com/a/1"), (.text, "Look: https://x.com/a/1")])
		== "https://x.com/a/1\nLook: https://x.com/a/1",
	"a selection that looks like a link is still independent text")
check(
	Inbox.joined([(.text, " \n"), (.text, "\n\tif ready:\n\t    return value  \n")]) == "\n\tif ready:\n\t    return value  \n",
	"blank items go but a code selection keeps its whitespace")
check(Inbox.joined([(.text, " \n"), (.text, "")]) == nil, "blank text is nothing")

check(Inbox.name(suggested: "IMG_0001.HEIC", type: .jpeg) == "IMG_0001.jpeg", "a transcoded image takes its type's extension")
check(Inbox.name(suggested: "Screenshot", type: .png) == "Screenshot.png", "a name without an extension gets one")
check(Inbox.name(suggested: "trip.summer", type: .jpeg) == "trip.summer.jpeg", "an unknown extension is part of the name")
check(Inbox.name(suggested: nil, type: .gif) == "Image.gif", "an image without a name is \"Image\"")
check(Inbox.name(suggested: " ../a/b:c ", type: .png) == "-a-b-c.png", "a name is one path component, not hidden")
check(Inbox.name(suggested: "..", type: .png) == "Image.png", "a name of dots is \"Image\"")
check(Inbox.name(suggested: String(repeating: "x", count: 300), type: .png).count == 104, "a long name is cut")
check(
	Inbox.unique(["a.png", "b.png", "a.png", "A.PNG", "a 2.png"]) == ["a.png", "b.png", "a 3.png", "A 4.PNG", "a 2.png"],
	"names shown twice are numbered, past names given later, ignoring case")
check(Inbox.unique(["x", "x"]) == ["x", "x 2"], "a name without an extension is numbered too")

let root = FileManager.default.temporaryDirectory.appendingPathComponent("inbox-test-\(UUID().uuidString)")
let inbox = root.appendingPathComponent("Inbox")
func listing(_ url: URL) -> [String] {
	((try? FileManager.default.contentsOfDirectory(atPath: url.path)) ?? []).sorted()
}
/// A 3×2 TIFF, an image type the extension transcodes.
func tiff() -> URL {
	let url = root.appendingPathComponent("source.tiff")
	let context = CGContext(
		data: nil, width: 3, height: 2, bitsPerComponent: 8, bytesPerRow: 0,
		space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
	context.setFillColor(red: 1, green: 0, blue: 0, alpha: 1)
	context.fill(CGRect(x: 0, y: 0, width: 3, height: 2))
	let destination = CGImageDestinationCreateWithURL(url as CFURL, UTType.tiff.identifier as CFString, 1, nil)!
	CGImageDestinationAddImage(destination, context.makeImage()!, nil)
	_ = CGImageDestinationFinalize(destination)
	return url
}
do {
	try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
	let source = tiff()
	let share = try Inbox.Share(inbox: inbox)
	try share.add(2, data: Data("third".utf8), name: "shot.png")
	try share.add(0, copying: source, name: "shot.png")
	try share.add(1, transcoding: CGImageSourceCreateWithURL(source as CFURL, nil)!, name: "photo.jpeg")
	try share.write(text: "Ünï https://x.com")
	check(listing(inbox) == ["." + share.id], "a share being written is hidden")
	let complete = try share.commit()
	check(listing(inbox) == [share.id] && complete.lastPathComponent == share.id, "a committed share is renamed to its id")
	check(
		listing(complete) == ["0", "1", "2", "text"],
		"each image is in the directory of its index, the text beside them")
	check(
		(try? String(contentsOf: complete.appendingPathComponent("text"), encoding: .utf8)) == "Ünï https://x.com",
		"the text is written as UTF-8")
	check(
		listing(complete.appendingPathComponent("0")) == ["shot.png"]
			&& listing(complete.appendingPathComponent("2")) == ["shot 2.png"],
		"the second image of a name is numbered in the order the user picked")
	check(
		FileManager.default.contentsEqual(
			atPath: complete.appendingPathComponent("0/shot.png").path, andPath: source.path),
		"a kept image is copied as it is")
	check(
		(try? Data(contentsOf: complete.appendingPathComponent("2/shot 2.png"))) == Data("third".utf8),
		"an image's data is written as it is")
	let jpeg = CGImageSourceCreateWithURL(complete.appendingPathComponent("1/photo.jpeg") as CFURL, nil)
	let size = jpeg.flatMap { CGImageSourceCopyPropertiesAtIndex($0, 0, nil) as? [CFString: Any] }
	check(
		(jpeg.flatMap(CGImageSourceGetType) as String?) == UTType.jpeg.identifier
			&& size?[kCGImagePropertyPixelWidth] as? Int == 3 && size?[kCGImagePropertyPixelHeight] as? Int == 2,
		"a transcoded image is a JPEG of the same size")
	let dropped = try Inbox.Share(inbox: inbox)
	try dropped.add(0, data: Data("x".utf8), name: "x.png")
	dropped.discard()
	check(listing(inbox) == [share.id], "a discarded share leaves nothing")
	check(
		(try? Inbox.Share(inbox: inbox).add(0, transcoding: CGImageSourceCreateWithData(Data("no image".utf8) as CFData, nil)!, name: "x.jpeg"))
			== nil,
		"what is not an image does not transcode")
} catch {
	check(false, "the inbox is written: \(error)")
}
try? FileManager.default.removeItem(at: root)

print(failures == 0 ? "extensions: all checks passed" : "extensions: \(failures) checks failed")
exit(failures == 0 ? 0 : 1)
