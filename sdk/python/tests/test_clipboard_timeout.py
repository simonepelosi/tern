from __future__ import annotations

import os
import time

import pytest
from conftest import Term

from tern_sdk import input as input_mod
from tern_sdk import session as session_mod
from tern_sdk.keys import Key
from tern_sdk.session import Session


class _QuietClock:
    """Virtual clock feeding scripted `(bytes, quiet_before)` chunks to `Session`.

    A chunk arrives once `quiet_before` seconds have elapsed since the previous chunk;
    `None` from `read` advances the clock by the requested wait, like a real timeout.
    """

    def __init__(self, monkeypatch: pytest.MonkeyPatch, start: float = 1000.0) -> None:
        self.now = start
        self.last_data = start
        self.steps: list[tuple[bytes, float]] = []
        self.waits: list[float | None] = []
        monkeypatch.setattr(time, "monotonic", lambda: self.now)

    def push(self, data: bytes, quiet: float) -> None:
        self.steps.append((data, quiet))

    def read(self, timeout: float | None) -> bytes | None:
        self.waits.append(timeout)
        if self.steps:
            data, quiet = self.steps[0]
            elapsed = self.now - self.last_data
            if timeout is None or elapsed + timeout >= quiet:
                self.now = self.last_data + quiet
                self.last_data = self.now
                self.steps.pop(0)
                return data
        self.now += timeout if timeout is not None else session_mod.PACKET_AFTER * 4
        return None


def test_oversized_clipboard_abandons_after_quiet_and_recovers_keys(
    connected: Session, term: Term, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(input_mod, "MAX_MESSAGE", 64)
    clock = _QuietClock(monkeypatch)
    monkeypatch.setattr(connected._reader, "read", clock.read)
    try:
        # Unterminated clipboard packet past MAX_MESSAGE with no terminator or control byte yet.
        clock.push(b"\x1b]5522;" + b"a" * 200, 0.0)
        # Plain keys typed only after the packet has gone quiet past PACKET_AFTER.
        clock.push(b"ok", session_mod.PACKET_AFTER + 0.5)

        assert connected.poll(20.0) == Key("o", "o")
        assert connected.poll(0.1) == Key("k", "k")
        assert clock.steps == []
    finally:
        monkeypatch.undo()
        os.close(term.in_w)


def test_oversized_clipboard_body_before_quiet_is_never_flushed_as_keys(
    connected: Session, term: Term, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(input_mod, "MAX_MESSAGE", 64)
    clock = _QuietClock(monkeypatch)
    monkeypatch.setattr(connected._reader, "read", clock.read)
    try:
        # More payload chunks arrive within PACKET_AFTER, so intermediate flushes must
        # not turn skipped payload into keys, and the packet still abandons once quiet.
        chunk = b"b" * 40
        clock.push(b"\x1b]5522;" + chunk * 2, 0.0)
        for _ in range(7):
            clock.push(chunk, session_mod.FLUSH_AFTER * 2)
        clock.push(b"z", session_mod.PACKET_AFTER + 0.5)

        seen: list[object] = []
        while (item := connected.poll(20.0)) is not None:
            seen.append(item)
        assert seen == [Key("z", "z")]
    finally:
        monkeypatch.undo()
        os.close(term.in_w)


def test_parser_pending_tracks_oversized_clipboard_discard(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(input_mod, "MAX_MESSAGE", 64)
    parser = input_mod.InputParser()
    assert parser.pending is False

    # Skipped bytes are deleted from the buffer, but the packet is still open.
    assert parser.feed(b"\x1b]5522;" + b"x" * 200) == []
    assert parser.pending is True

    # Intermediate 30ms idle flushes keep skipping and report input as still held.
    assert parser.flush() == []
    assert parser.pending is True
    assert parser.feed(b"y" * 40) == []
    assert parser.pending is True

    # Abandoning after packet timeout releases the hold and lets keys through.
    assert parser._abandon() == []
    assert parser.pending is False
    assert parser.feed(b"ok") == [b"ok"]
    assert parser.pending is False


def test_parser_tsp_discard_is_not_timeout_releasable_and_skips_to_bel_or_st(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(input_mod, "MAX_MESSAGE", 64)
    parser = input_mod.InputParser()
    assert parser.feed(b"\x1b_tsp;" + b"x" * 200) == []
    assert parser.pending is False

    # Neither flush nor packet timeout may release TSP packet bytes as keys.
    assert parser.flush() == []
    assert parser._abandon() == []
    assert parser.pending is False

    # Only a real terminator (ST here; BEL above on other paths) ends the skip.
    assert parser.feed(b"rest\x1b\\ok") == [b"ok"]
    assert parser.pending is False

    # A trailing ESC kept for ST disambiguation also survives timeout without hold loops.
    parser2 = input_mod.InputParser()
    assert parser2.feed(b"\x1b_tsp;" + b"x" * 200) == []
    assert parser2.feed(b"\x1b") == []
    assert parser2.pending is False
    assert parser2._abandon() == []
    assert parser2.pending is False
    assert parser2.feed(b"\\after") == [b"after"]


def test_oversized_tsp_discard_quiet_does_not_spin_or_leak_body(
    connected: Session, term: Term, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(input_mod, "MAX_MESSAGE", 64)
    clock = _QuietClock(monkeypatch)
    monkeypatch.setattr(connected._reader, "read", clock.read)
    try:
        clock.push(b"\x1b_tsp;" + b"x" * 200, 0.0)
        clock.push(b"rest\x07ok", session_mod.PACKET_AFTER * 3)

        assert connected.poll(20.0) == Key("o", "o")
        assert connected.poll(0.1) == Key("k", "k")
        assert clock.steps == []
        # Blocking reads waited the full timeout instead of waking on FLUSH_AFTER.
        assert len(clock.waits) <= 4
        assert all(w is None or w <= 0 or w > session_mod.PACKET_AFTER for w in clock.waits)
    finally:
        monkeypatch.undo()
        os.close(term.in_w)
