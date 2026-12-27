package tern

import "bytes"

// MaxInputMessage is the size past which a TSP or clipboard message on input is dropped.
const MaxInputMessage = 32 << 20

// Item is one thing the input parser found, in input order. Exactly one of
// Keys (pass-through bytes), Reply, Event, DA1 or Clipboard is set.
type Item struct {
	// Keys are bytes that are not TSP, passed through exactly.
	Keys []byte
	// Reply is a decoded r message.
	Reply *Reply
	// Event is a decoded e message.
	Event Event
	// DA1 marks a primary device attributes answer (ESC [ ? … c).
	DA1 bool
	// Clipboard is an OSC 5522 packet body (the bytes after "5522;"); non-nil only for a clipboard item.
	Clipboard []byte
}

// parserState is what the parser is in the middle of.
type parserState int

const (
	// stateGround: looking for the next ESC.
	stateGround parserState = iota
	// stateTSP: inside a recognized TSP message, waiting for its terminator.
	stateTSP
	// stateDrop: inside an oversized TSP message, discarding to its terminator.
	stateDrop
	// statePaste: inside a bracketed paste, passing everything through.
	statePaste
	// stateClipboard: inside an OSC 5522 packet, waiting for its terminator.
	stateClipboard
	// stateDropClipboard: inside an oversized OSC 5522 packet, discarding to
	// its end.
	stateDropClipboard
)

// Parser splits TSP replies and events, DA1 answers and OSC 5522 clipboard
// packets out of a pty's input and passes every other byte through as keys.
// Feed it bytes as they arrive; call Flush after a pause to release undecided
// prefixes. A clipboard packet holds no control bytes, so one before BEL or ST
// (Ctrl+C, the ESC of a key) breaks it off: the packet is dropped and that
// byte starts what follows. It is not safe for concurrent use.
type Parser struct {
	buf   []byte
	state parserState
	// open is the length of the opener at the start of buf in stateTSP or stateClipboard.
	open int
	// scanned is how far into buf a terminator or a CSI's final byte has been
	// looked for.
	scanned int
	items   []Item
}

var (
	apcTSP       = []byte("\x1b_tsp;")
	oscTSP       = []byte("\x1b]877;tsp;")
	oscClipboard = []byte("\x1b]5522;")
	pasteOn      = []byte("\x1b[200~")
	pasteOff     = []byte("\x1b[201~")
)

// Feed parses p and returns the items it completed.
func (p *Parser) Feed(data []byte) []Item {
	p.buf = append(p.buf, data...)
	p.run(false)
	return p.take()
}

// Flush releases an undecided prefix (a lone ESC, a partial CSI) as keys.
// A TSP or clipboard message already recognized and a partial paste end
// marker are kept.
func (p *Parser) Flush() []Item {
	p.run(true)
	return p.take()
}

// inPacket reports whether a clipboard packet waits for its terminator.
func (p *Parser) inPacket() bool {
	return p.state == stateClipboard || p.state == stateDropClipboard
}

// abandon drops a clipboard packet whose end never came, then flushes: an ESC
// it ended with is a key.
func (p *Parser) abandon() []Item {
	if p.inPacket() {
		p.dropHeld()
		p.state = stateGround
	}
	return p.Flush()
}

// dropHeld discards the message in buf but a trailing ESC, which may start
// an ST.
func (p *Parser) dropHeld() {
	keep := 0
	if bytes.HasSuffix(p.buf, []byte{0x1b}) {
		keep = 1
	}
	p.buf = append(p.buf[:0], p.buf[len(p.buf)-keep:]...)
	p.open, p.scanned = 0, 0
}

// take returns and clears the completed items.
func (p *Parser) take() []Item {
	out := p.items
	p.items = nil
	return out
}

// keys appends pass-through bytes, joining them with a previous keys item.
func (p *Parser) keys(b []byte) {
	if len(b) == 0 {
		return
	}
	if n := len(p.items); n > 0 && p.items[n-1].Keys != nil {
		p.items[n-1].Keys = append(p.items[n-1].Keys, b...)
		return
	}
	p.items = append(p.items, Item{Keys: bytes.Clone(b)})
}

// consume drops the first n bytes of buf.
func (p *Parser) consume(n int) {
	p.buf = p.buf[n:]
	if len(p.buf) == 0 {
		p.buf = nil
	}
}

// run parses as much of buf as can be decided; flush releases what can't.
func (p *Parser) run(flush bool) {
	for len(p.buf) > 0 {
		switch p.state {
		case statePaste:
			if !p.paste() {
				return
			}
		case stateTSP, stateDrop, stateClipboard, stateDropClipboard:
			if !p.message() {
				return
			}
		default:
			if !p.ground(flush) {
				return
			}
		}
	}
}

// paste passes bytes through until the end of the paste; false when it
// needs more input.
func (p *Parser) paste() bool {
	if i := bytes.Index(p.buf, pasteOff); i >= 0 {
		p.keys(p.buf[:i+len(pasteOff)])
		p.consume(i + len(pasteOff))
		p.state = stateGround
		return true
	}
	hold := partialSuffix(p.buf, pasteOff)
	p.keys(p.buf[:len(p.buf)-hold])
	p.consume(len(p.buf) - hold)
	return false
}

// partialSuffix is the length of the longest suffix of b that is a proper
// prefix of marker.
func partialSuffix(b, marker []byte) int {
	for n := min(len(marker)-1, len(b)); n > 0; n-- {
		if bytes.HasPrefix(marker, b[len(b)-n:]) {
			return n
		}
	}
	return 0
}

// message looks for the end of the TSP or clipboard message at the start of
// buf, or the control byte that breaks a clipboard packet off (term 0); false
// when it needs more input.
func (p *Parser) message() bool {
	packet := p.inPacket()
	end, term := -1, 0
	for i := max(p.scanned, p.open); i < len(p.buf); i++ {
		if p.buf[i] == 0x07 {
			end, term = i, 1
			break
		}
		if p.buf[i] == 0x1b && i+1 < len(p.buf) && p.buf[i+1] == '\\' {
			end, term = i, 2
			break
		}
		if packet && (p.buf[i] < 0x20 || p.buf[i] == 0x7f) && (p.buf[i] != 0x1b || i+1 < len(p.buf)) {
			end = i
			break
		}
	}
	if end < 0 {
		p.scanned = max(len(p.buf)-1, p.open)
		if len(p.buf) > MaxInputMessage {
			switch p.state {
			case stateTSP:
				p.state = stateDrop
			case stateClipboard:
				p.state = stateDropClipboard
			}
		}
		if p.state == stateDrop || p.state == stateDropClipboard {
			p.dropHeld()
		}
		return false
	}
	if (p.state == stateTSP || p.state == stateClipboard) && term > 0 && end+term <= MaxInputMessage {
		if p.state == stateClipboard {
			p.items = append(p.items, Item{Clipboard: append([]byte{}, p.buf[p.open:end]...)})
		} else {
			p.deliver(p.buf[p.open:end])
		}
	}
	p.consume(end + term)
	p.state, p.open, p.scanned = stateGround, 0, 0
	return true
}

// deliver decodes one message's data after "tsp;" and keeps r and e bodies
// that are JSON objects.
func (p *Parser) deliver(inner []byte) {
	m, ok := SplitMessage(inner)
	if !ok {
		return
	}
	switch m.Verb {
	case VerbReply:
		if r, ok := decodeReply(m.Body); ok {
			p.items = append(p.items, Item{Reply: r})
		}
	case VerbEvent:
		if ev, ok := DecodeEvent(m.Body); ok {
			p.items = append(p.items, Item{Event: ev})
		}
	}
}

// ground passes bytes through up to the next escape sequence and decides
// it; false when it needs more input.
func (p *Parser) ground(flush bool) bool {
	esc := bytes.IndexByte(p.buf, 0x1b)
	if esc < 0 {
		p.keys(p.buf)
		p.consume(len(p.buf))
		return false
	}
	if esc > 0 {
		p.keys(p.buf[:esc])
		p.consume(esc)
	}
	n, kind := p.sequence()
	if kind == seqUndecided {
		if flush {
			p.keys(p.buf)
			p.consume(len(p.buf))
			p.scanned = 0
		}
		return false
	}
	p.scanned = 0
	switch kind {
	case seqTSP:
		p.state, p.open, p.scanned = stateTSP, n, n
	case seqClipboard:
		p.state, p.open, p.scanned = stateClipboard, n, n
	case seqDA1:
		p.items = append(p.items, Item{DA1: true})
		p.consume(n)
	case seqPaste:
		p.keys(p.buf[:n])
		p.consume(n)
		p.state = statePaste
	default:
		p.keys(p.buf[:n])
		p.consume(n)
	}
	return true
}

// seqKind classifies the escape sequence at the start of buf.
type seqKind int

const (
	seqUndecided seqKind = iota
	seqKeys
	seqTSP
	seqDA1
	seqPaste
	seqClipboard
)

// sequence classifies the escape sequence at the start of buf and gives the
// bytes it decides (the opener for TSP or a clipboard packet).
func (p *Parser) sequence() (int, seqKind) {
	b := p.buf
	if len(b) < 2 {
		return 0, seqUndecided
	}
	switch b[1] {
	case '_':
		return opener(b, apcTSP, seqTSP)
	case ']':
		n, kind := opener(b, oscTSP, seqTSP)
		if kind == seqTSP {
			return n, seqTSP
		}
		n2, kind2 := opener(b, oscClipboard, seqClipboard)
		if kind2 == seqClipboard {
			return n2, seqClipboard
		}
		if kind == seqUndecided || kind2 == seqUndecided {
			return 0, seqUndecided
		}
		return 2, seqKeys
	case '[':
		n, kind := csi(b, p.scanned)
		if kind == seqUndecided {
			p.scanned = len(b)
		}
		return n, kind
	}
	return 1, seqKeys
}

// opener matches open at the start of b: decided kind, undecided while b is
// a prefix of it, else the two-byte introducer as keys.
func opener(b, open []byte, kind seqKind) (int, seqKind) {
	if bytes.HasPrefix(b, open) {
		return len(open), kind
	}
	if bytes.HasPrefix(open, b) {
		return 0, seqUndecided
	}
	return 2, seqKeys
}

// csiFinal is the index of the byte that ends the parameters and intermediates
// of the CSI sequence at the start of b, len(b) when there is none yet. The
// first scanned bytes are known to hold none.
func csiFinal(b []byte, scanned int) int {
	i := max(scanned, 2)
	if b[i-1] >= 0x30 { // No intermediate yet.
		for i < len(b) && b[i] >= 0x30 && b[i] <= 0x3f {
			i++
		}
	}
	for i < len(b) && b[i] >= 0x20 && b[i] <= 0x2f {
		i++
	}
	return i
}

// csi decides the CSI sequence at the start of b, whose first scanned bytes
// did not.
func csi(b []byte, scanned int) (int, seqKind) {
	i := csiFinal(b, scanned)
	if i >= len(b) {
		return 0, seqUndecided
	}
	if b[i] < 0x40 || b[i] > 0x7e {
		return i, seqKeys
	}
	n := i + 1
	seq := b[:n]
	if bytes.Equal(seq, pasteOn) {
		return n, seqPaste
	}
	if b[i] == 'c' && i >= 3 && b[2] == '?' && da1Params(seq[3:i]) {
		return n, seqDA1
	}
	return n, seqKeys
}

// da1Params reports whether p holds only digits and ';'.
func da1Params(p []byte) bool {
	for _, c := range p {
		if c != ';' && (c < '0' || c > '9') {
			return false
		}
	}
	return true
}
