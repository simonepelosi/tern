# Intercepts typed ACP agent CLIs (`claude`, `codex`, `copilot`, `agy`, `vibe`,
# `opencode`, `pi`) at
# Enter so aliases (which are functions in fish), `command <cli>`, leading
# `VAR=val` / `env` prefixes, simple wrapper functions and absolute paths open
# in Tern's ACP chat instead of bypassing the wrapper functions in
# kitty-shell-integration.fish. Sourced when `TERN_ACP` is set.
#
# When `tern-ask.fish` is also loaded, `__tern_ask_enter` / `__tern_ask_run`
# delegate non-`?` lines to `__tern_acp_enter` / `__tern_acp_run`; otherwise
# this file binds Enter itself at the first prompt. Original lines stay on
# screen, in history and in OSC 133;C verbatim, so alias expansions and secrets
# never leak.

function __tern_acp_tokenize --description "Tokenizes a single simple fish command into __tern_acp_toks"
	set --local str $argv[1]
	set --global __tern_acp_toks
	set --local in_sq 0
	set --local in_dq 0
	set --local esc 0
	set --local has_tok 0
	set --local cur ''
	for ch in (string split '' -- $str)
		if test $esc -eq 1
			set cur "$cur$ch"
			set esc 0
			continue
		end
		if test $in_sq -eq 1
			set cur "$cur$ch"
			if test "$ch" = '\\'
				set esc 1
			else if test "$ch" = "'"
				set in_sq 0
			end
			continue
		end
		if test $in_dq -eq 1
			set cur "$cur$ch"
			if test "$ch" = '\\'
				set esc 1
			else if test "$ch" = '"'
				set in_dq 0
			end
			continue
		end
		switch $ch
			case ' ' \t
				if test $has_tok -eq 1
					set --append __tern_acp_toks $cur
					set cur ''
					set has_tok 0
				end
			case \n \r '|' '&' ';' '<' '>' '(' ')' '{' '}'
				return 1
			case '#'
				if test $has_tok -eq 0
					break
				end
				set cur "$cur$ch"
				set has_tok 1
			case "'"
				set in_sq 1
				set cur "$cur'"
				set has_tok 1
			case '"'
				set in_dq 1
				set cur "$cur\""
				set has_tok 1
			case '\\'
				set esc 1
				set cur "$cur\\"
				set has_tok 1
			case '*'
				set cur "$cur$ch"
				set has_tok 1
		end
	end
	if test $in_sq -ne 0 -o $in_dq -ne 0 -o $esc -ne 0
		return 1
	end
	if test $has_tok -eq 1
		set --append __tern_acp_toks $cur
	end
	test (count $__tern_acp_toks) -gt 0
end

function __tern_acp_unquote --description "Unquotes a simple command word"
	set --local in_sq 0
	set --local in_dq 0
	set --local esc 0
	set --local out ''
	for ch in (string split '' -- $argv[1])
		if test $esc -eq 1
			set out "$out$ch"
			set esc 0
			continue
		end
		if test $in_sq -eq 1
			if test "$ch" = '\\'
				set esc 1
			else if test "$ch" = "'"
				set in_sq 0
			else
				set out "$out$ch"
			end
			continue
		end
		if test $in_dq -eq 1
			if test "$ch" = '\\'
				set esc 1
			else if test "$ch" = '"'
				set in_dq 0
			else
				set out "$out$ch"
			end
			continue
		end
		switch $ch
			case "'"
				set in_sq 1
			case '"'
				set in_dq 1
			case '\\'
				set esc 1
			case '*'
				set out "$out$ch"
		end
	end
	printf '%s' $out
end

function __tern_acp_resolve --description "Resolves a command line into __tern_acp_cmd if it invokes an ACP CLI"
	test -n "$TERN_ACP"; and command -q -- $TERN_ACP; or return 1
	__tern_acp_tokenize $argv[1]; or return 1
	set --local words $__tern_acp_toks
	set --erase __tern_acp_toks

	set --local envs
	set --local seen
	set --local no_func 0
	set --local rewrote 0
	set --local depth 0
	set --local cli ''

	while test (count $words) -gt 0
		while test (count $words) -gt 0; and string match -qr '^[A-Za-z_][A-Za-z0-9_]*=' -- $words[1]
			switch $words[1]
				case 'TERN_TSP=0' 'TERN_TSP="0"' "TERN_TSP='0'"
					return 1
			end
			set --append envs $words[1]
			set words $words[2..-1]
			set rewrote 1
		end
		test (count $words) -gt 0; or return 1
		set --local tok $words[1]

		if test "$tok" = command
			set words $words[2..-1]
			test (count $words) -gt 0; or return 1
			if test "$words[1]" = '--'
				set words $words[2..-1]
				test (count $words) -gt 0; or return 1
			else if string match -q -- '-*' $words[1]
				return 1
			end
			set no_func 1
			set rewrote 1
			continue
		end

		if test "$tok" = env; and begin; test $no_func -eq 1; or not functions -q env; end
			set words $words[2..-1]
			test (count $words) -gt 0; or return 1
			string match -q -- '-*' $words[1]; and return 1
			set no_func 1
			set rewrote 1
			continue
		end

		if test $no_func -eq 0 -a $depth -lt 8; and not string match -qr "['\"\\\\]" -- $tok; and not contains -- $tok $seen; and functions -q -- $tok
			set --local def (functions --no-details -- $tok)
			test (count $def) -ge 3; or return 1
			set --local body_lines
			for l in $def[2..-2]
				set --local trimmed (string trim -- $l)
				test -z "$trimmed"; and continue
				string match -q '#*' -- $trimmed; and continue
				set --append body_lines $trimmed
			end
			test (count $body_lines) -eq 1; or return 1
			set --local body (string replace -r ';\s*$' '' -- $body_lines[1])
			if test "$body" = "__ksi_acp $tok \$argv"
				test $rewrote -eq 1; or return 1
				set cli $tok
				set words $words[2..-1]
				break
			end
			__tern_acp_tokenize $body; or return 1
			set --local exp $__tern_acp_toks
			set --erase __tern_acp_toks
			switch $exp[-1]
				case '$argv' '"$argv"'
					set exp $exp[1..-2]
					test (count $exp) -gt 0; or return 1
					string match -qr '\$argv' -- (string join ' ' -- $exp); and return 1
					set words $exp $words[2..-1]
				case '*'
					test (count $words) -eq 1; or return 1
					string match -qr '\$argv' -- (string join ' ' -- $exp); and return 1
					set words $exp
			end
			set --append seen $tok
			set depth (math $depth + 1)
			set rewrote 1
			continue
		end

		set --local cmd (__tern_acp_unquote $tok)
		switch $cmd
			case claude codex copilot agy vibe opencode pi
				set cli $cmd
			# No `vibe`, `opencode` or `pi` by path: the fallback would run the bare
			# name PATH resolves, not the binary an explicit path names.
			case '/*/claude' '/*/codex' '/*/copilot' '/*/agy'
				set cli (string replace -r '^.*/' '' -- $cmd)
				set rewrote 1
			case '*'
				return 1
		end
		set words $words[2..-1]
		break
	end

	test -n "$cli"; or return 1
	if test $rewrote -eq 0; and functions -q -- $cli
		set --local def (functions --no-details -- $cli)
		if test (count $def) -eq 3; and test (string trim -- $def[2]) = "__ksi_acp $cli \$argv"
			return 1
		end
	end

	set --local qtern (string escape -- $TERN_ACP)
	set --global __tern_acp_cmd (string join ' ' -- $envs command $qtern acp "--typed=$cli" $words)
	return 0
end

function __tern_acp_enter --description "Holds a resolved ACP CLI line for __tern_acp_run, or executes normally"
	set --local line (commandline | string collect)
	if not __tern_acp_resolve $line
		commandline -f execute
		return
	end
	set --global __tern_acp_line $line
	commandline -r ''
end

function __tern_acp_run --description "Runs the ACP CLI command __tern_acp_enter held"
	set -q __tern_acp_cmd; or return
	set --local line $__tern_acp_line
	set --local cmd $__tern_acp_cmd
	set --erase __tern_acp_line __tern_acp_cmd
	if not string match -qr '^\s' -- $line
		history append -- $line 2>/dev/null
	end
	printf '\e[K%s\n' $line >/dev/tty
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;C;cmdline_url=%s\a' (string escape --style=url -- $line)
	__ksi_title $line
	test "$__ksi_cursor_on" = 1; and __ksi_printf '\e[2 q'
	eval $cmd
	set --local ret $status
	set -q __tern_ask_status; and set --global __tern_ask_status $ret
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;D;%s\a' $ret
	test "$__ksi_cursor_on" = 1; and __ksi_printf '\e[5 q'
	__ksi_title $PWD
	commandline -f repaint
end

function __tern_acp_install --on-event fish_prompt --description "Takes over Enter for ACP CLIs unless tern-ask or the user bound it"
	functions --erase __tern_acp_install
	functions -q __tern_ask_enter; and return
	for key in enter ctrl-j
		bind --user $key >/dev/null 2>&1; and continue
		bind $key __tern_acp_enter __tern_acp_run
		bind -M insert $key __tern_acp_enter __tern_acp_run
	end
end
