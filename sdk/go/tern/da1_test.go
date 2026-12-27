package tern

import (
	"context"
	"errors"
	"reflect"
	"testing"
)

type daPart struct {
	keys string
	da1  bool
}

func summarizeItems(items []Item) []daPart {
	var out []daPart
	for _, it := range items {
		if len(it.Keys) > 0 {
			if len(out) > 0 && !out[len(out)-1].da1 {
				out[len(out)-1].keys += string(it.Keys)
			} else {
				out = append(out, daPart{keys: string(it.Keys)})
			}
		}
		if it.DA1 {
			out = append(out, daPart{da1: true})
		}
	}
	return out
}

func TestParserDA1ParameterlessAndParameters(t *testing.T) {
	cases := []struct {
		name  string
		input string
		want  []daPart
	}{
		{"parameterless", "\x1b[?c", []daPart{{da1: true}}},
		{"parameterless adjacent", "\x1b[?c\x1b[?c", []daPart{{da1: true}, {da1: true}}},
		{"parameterless then keys", "\x1b[?cok", []daPart{{da1: true}, {keys: "ok"}}},
		{"keys around parameterless", "a\x1b[?cb", []daPart{{keys: "a"}, {da1: true}, {keys: "b"}}},
		{"standard", "\x1b[?62;c", []daPart{{da1: true}}},
		{"standard multiple", "\x1b[?62;52;c", []daPart{{da1: true}}},
		{"non-private c is keys", "\x1b[c", []daPart{{keys: "\x1b[c"}}},
		{"non digit params are keys", "\x1b[?62:1c", []daPart{{keys: "\x1b[?62:1c"}}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			for split := 0; split <= len(c.input); split++ {
				var p Parser
				got := p.Feed([]byte(c.input[:split]))
				got = append(got, p.Feed([]byte(c.input[split:]))...)
				got = append(got, p.Flush()...)
				if s := summarizeItems(got); !reflect.DeepEqual(s, c.want) {
					t.Fatalf("split %d: got %+v, want %+v", split, s, c.want)
				}
			}
		})
	}
}

func TestParserDA1FlushAndPasteBoundaries(t *testing.T) {
	var p Parser
	if got := summarizeItems(p.Feed([]byte("\x1b[?"))); len(got) != 0 {
		t.Fatalf("partial CSI emitted before flush: %+v", got)
	}
	if got := summarizeItems(p.Flush()); !reflect.DeepEqual(got, []daPart{{keys: "\x1b[?"}}) {
		t.Fatalf("partial CSI flush: %+v", got)
	}

	p = Parser{}
	paste := "\x1b[200~\x1b[?c\x1b[201~"
	if got := summarizeItems(append(p.Feed([]byte(paste)), p.Flush()...)); !reflect.DeepEqual(got, []daPart{{keys: paste}}) {
		t.Fatalf("DA1 inside paste must pass through as keys: %+v", got)
	}
}

func TestConnectBareDA1IsUnsupported(t *testing.T) {
	ft, opts := newTerm(t)
	type result struct {
		s   *Session
		err error
	}
	res := make(chan result, 1)
	go func() {
		s, err := Connect(context.Background(), opts)
		res <- result{s, err}
	}()
	ft.expect(VerbQuery)
	// An ignored parameterless DA1 lets the hello reply in the same write complete the handshake.
	ft.send("\x1b[?c" + helloReply)
	r := <-res
	if r.s != nil {
		_ = r.s.Close()
	}
	if !errors.Is(r.err, ErrUnsupported) {
		t.Fatalf("err %v", r.err)
	}
	if ft.rawOn.Load() != 0 {
		t.Fatal("tty not restored")
	}
}
