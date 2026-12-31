# ACP agent CLIs for the nushell integration: with TERN_ACP set (Tern's
# executable), `claude`, `codex`, `copilot`, `agy`, `vibe`, `opencode` and `pi`
# open as ACP chats through `tern acp`. The terminal has nu read this file after tern-integration.nu
# only while TERN_ACP is set, so the commands stand in for ones the user's
# own files define. A TERN_ACP that no longer runs leaves the CLI itself.

def --wrapped claude [...args] {
	if (which ($env.TERN_ACP? | default "") | is-not-empty) {
		^$env.TERN_ACP acp --typed=claude ...$args
	} else {
		^claude ...$args
	}
}

def --wrapped codex [...args] {
	if (which ($env.TERN_ACP? | default "") | is-not-empty) {
		^$env.TERN_ACP acp --typed=codex ...$args
	} else {
		^codex ...$args
	}
}

def --wrapped copilot [...args] {
	if (which ($env.TERN_ACP? | default "") | is-not-empty) {
		^$env.TERN_ACP acp --typed=copilot ...$args
	} else {
		^copilot ...$args
	}
}

def --wrapped agy [...args] {
	if (which ($env.TERN_ACP? | default "") | is-not-empty) {
		^$env.TERN_ACP acp --typed=agy ...$args
	} else {
		^agy ...$args
	}
}

def --wrapped vibe [...args] {
	if (which ($env.TERN_ACP? | default "") | is-not-empty) {
		^$env.TERN_ACP acp --typed=vibe ...$args
	} else {
		^vibe ...$args
	}
}

def --wrapped opencode [...args] {
	if (which ($env.TERN_ACP? | default "") | is-not-empty) {
		^$env.TERN_ACP acp --typed=opencode ...$args
	} else {
		^opencode ...$args
	}
}

def --wrapped pi [...args] {
	if (which ($env.TERN_ACP? | default "") | is-not-empty) {
		^$env.TERN_ACP acp --typed=pi ...$args
	} else {
		^pi ...$args
	}
}
