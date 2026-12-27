//go:build darwin || linux || freebsd || netbsd || openbsd || dragonfly

package tern

import (
	"errors"
	"os"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

func TestPollReadInvalidFD(t *testing.T) {
	f := os.NewFile(1<<30, "invalid")
	defer f.Close()
	chunks := make(chan readResult, 1)
	done := make(chan struct{})
	defer close(done)
	go pollRead(f, chunks, done)

	select {
	case result := <-chunks:
		if !errors.Is(result.err, unix.EBADF) {
			t.Fatalf("got %v, want EBADF", result.err)
		}
	case <-time.After(time.Second):
		t.Fatal("pollRead did not report the invalid descriptor")
	}
}
