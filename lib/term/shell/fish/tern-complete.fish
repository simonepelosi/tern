# Native completion for Tern (protocol: lib/term/src/completion.rs). Sourced by
# the fish integration when the pane has TERN_COMPLETE=1.
#
# Tab asks fish for the completions of the line up to the cursor
# (`complete -C`). One is inserted by fish's own `complete`; with several, the
# common prefix is inserted, the candidates go to the terminal as
#
#   ESC _ cmp;q;<json> ESC \
#
# and the widget waits up to 300 ms for `ESC _ cmp;ok;<id> ESC \`. Without it
# Tab runs fish's `complete`. With it the terminal shows the candidates and
# answers with `cmp;pick;<id>;{"w":…}` (the token becomes the pick, quoted) or
# `cmp;none;<id>;{"q":…}` (the token becomes `q`, the prefix plus what was
# typed while the list was open). A request carries at most 2000 candidates
# (`"more":true` when there are others) and `"find":true`: for one cut short,
# `cmp;find;<id>;{"f":…}` asks for those of all the candidates that the filter
# `f` finds, answered with `ESC _ cmp;found;<json> ESC \` while the wait goes
# on. Whenever the widget stops reading, `ESC _ cmp;end;<id> ESC \` tells the
# terminal so.
#
# fish's `read` cannot wait with a timeout, so the answer is read by `sh`,
# `stty` and `dd`. Tab is taken over at the first prompt, once the user's
# configuration has run, and left alone when that configuration binds it;
# `_tern_complete_skip` then says so.

status is-interactive; or return 0
test "$TERN_COMPLETE" = 1; or return 0
set -q TMUX; or set -q STY; or set -q ZELLIJ; and return 0

set --global __tern_cmp_id 0
set --global _tern_complete_skip ''

# Reads the terminal's answer to request `$1`: everything up to its `pick`,
# `none` or `find`, or what arrived within 300 ms when no `ok` did. With `$2`
# set the request was acked before: it waits for as long as it takes.
set --global __tern_cmp_reader '
esc=$(printf "\033")
st="$esc\\\\"
exec </dev/tty
old=$(stty -g)
acked=$2
if [ -n "$acked" ]; then
	stty -echo -icanon min 1 time 0
else
	stty -echo -icanon min 0 time 3
fi
buf=
while :; do
	chunk=$(dd bs=1024 count=1 2>/dev/null; echo x)
	chunk=${chunk%x}
	if [ -z "$chunk" ]; then
		[ -n "$acked" ] || break
		continue
	fi
	buf=$buf$chunk
	if [ -z "$acked" ]; then
		case $buf in
			*"${esc}_cmp;ok;$1$st"*) acked=1; stty min 1 time 0 ;;
			*) continue ;;
		esac
	fi
	case $buf in
		*"${esc}_cmp;pick;$1;"*"$st"*|*"${esc}_cmp;none;$1;"*"$st"*|*"${esc}_cmp;find;$1;"*"$st"*) break ;;
	esac
done
stty "$old"
printf "%s" "$buf"
'

# (`string` reads only a pipe that is its own, not a function's input.)
function __tern_cmp_escape --description "Prints each argument escaped for a JSON string, one per line"
	string replace -a -- '\\' '\\\\' $argv | string replace -a -- '"' '\\"' | string replace -a -- \t '\\t' | string replace -ra -- '[\x00-\x1f\x7f]' ''
end

function __tern_cmp_json --description "Prints argument 1 as a JSON string"
	printf '"%s"' (__tern_cmp_escape (string split -- \n $argv[1]) | string join '\\n')
end

function __tern_cmp_field --description "Prints string field argv[2] of JSON object argv[1], decoded"
	set -l m (string match -r -- '"'$argv[2]'":\s*"((?:[^"\\\\]|\\\\.)*)"' $argv[1]); or return 1
	# An escaped backslash is set aside first, so that it cannot start another
	# escape.
	set -l s (string replace -a -- '\\\\' \x1e "$m[2]" | string replace -a -- '\\"' '"' | string replace -a -- '\\/' / | string replace -a -- '\\t' \t | string replace -a -- '\\n' \n | string replace -a -- '\\r' \r | string collect)
	while set -l u (string match -r -- '\\\\u([0-9a-fA-F]{4})' "$s")
		set s (string replace -a -- $u[1] (printf "\u$u[2]") "$s" | string collect)
	end
	string replace -a -- \x1e '\\' "$s"
	return 0
end

# Candidate `$argv[1]` quoted for the command line. The typed token (`$argv[2]`)
# is kept as it is when the candidate extends it, and a leading `~user/` is
# never quoted, so `~` and `$` keep working.
function __tern_cmp_quote --description "Quotes a completion for the command line"
	set -l w $argv[1]
	set -l token $argv[2]
	set -l head ''
	set -l n (string length -- "$token")
	if test $n -gt 0; and test (string sub -l $n -- $w) = "$token"
		set head $token
		set w (string sub -s (math $n + 1) -- $w)
	else if string match -qr -- '^~[^/]*/' $w
		set head (string replace -r -- '/.*' / $w)
		set w (string replace -r -- '^[^/]*/' '' $w)
	end
	test -n "$w"; and set w (string escape --no-quoted -- $w)
	echo -- "$head$w"
end

# The candidates of the open request, for `__tern_cmp_items` and
# `__tern_cmp_found`: as fish gave them, as they are sent (a directory's
# without its trailing `/`), their descriptions, and whether they are commands.
set --global __tern_cmp_words
set --global __tern_cmp_names
set --global __tern_cmp_descs
set --global __tern_cmp_command ''

# Kinds: from the word's shape, the command position, the file system, and
# last the description fish gives.
function __tern_cmp_items --description "Prints the JSON members groups, items and more for the candidates at indices argv: at most 2000 and about 200 000 bytes"
	set -l more false
	set -l at $argv
	if test (count $at) -gt 2000
		set more true
		set at $at[1..2000]
	end
	set -l items
	if set -q at[1]
		set -l jw (__tern_cmp_escape $__tern_cmp_names[$at])
		set -l jd (__tern_cmp_escape $__tern_cmp_descs[$at])
		set -l size 0
		for n in (seq (count $at))
			set -l w $__tern_cmp_words[$at[$n]]
			set -l desc $__tern_cmp_descs[$at[$n]]
			set -l kind other
			switch $w
				case '-*'
					set kind option
				case '$*'
					set kind env
				case '*/'
					set kind dir
				case '*'
					set -l path $w
					string match -q -- '~*' $w; and set path (string replace -r -- '^~(?=/|$)' $HOME $w)
					if test -n "$__tern_cmp_command"
						if builtin -q -- $w
							set kind builtin
						else if abbr -q -- $w 2>/dev/null
							set kind alias
						else if functions -q -- $w
							set kind function
						else
							set kind command
						end
					else if test -L "$path"
						set kind link
					else if test -d "$path"
						set kind dir
					else if test -f "$path" -a -x "$path"
						set kind exec
					else if test -e "$path"
						set kind file
					else if string match -qi -- '*branch*' $desc; or string match -qi -- head $desc
						set kind branch
					else if string match -qir -- '(^|\s)tag$' $desc
						set kind tag
					else if string match -qir -- '^remote alias$|remote repo' $desc
						set kind remote
					else if string match -qir -- '^remote$|host' $desc
						set kind host
					else if string match -qi -- '*user*' $desc
						set kind user
					else if string match -qi -- 'variable*' $desc
						set kind env
					end
			end
			set -l item '{"w":"'$jw[$n]'"'
			test -n "$jd[$n]"; and set item $item',"d":"'$jd[$n]'"'
			set item $item',"k":"'$kind'"'
			test $kind = dir; and set item $item',"s":"/"'
			set item $item'}'
			set -l len (string length -- $item)
			if test (math $size + $len) -gt 199000
				set more true
				break
			end
			set -a items $item
			set size (math $size + $len + 1)
		end
	end
	# Quoted: with no items it is still one empty string.
	set -l list (string join , -- $items)
	echo -n '"groups":[],"items":['"$list"'],"more":'$more
end

function __tern_cmp_found --description "Answers the terminal's find (request argv[1], its JSON argv[2]) with the candidates its filter matches"
	# Those that hold the filter's characters in order, spaces aside and
	# ignoring case, as the list's filter matches them.
	set -l f (__tern_cmp_field $argv[2] f)
	set -l re '(?i)'(string join '.*' -- (string escape --style=regex -- (string split '' -- (string replace -a ' ' '' -- "$f"))))
	set -l hits
	for i in (seq (count $__tern_cmp_names))
		if string match -qr -- $re $__tern_cmp_names[$i]; or string match -qr -- $re $__tern_cmp_descs[$i]
			set -a hits $i
		end
	end
	printf '\e_cmp;found;%s\e\\\\' '{"id":'$argv[1]',"f":'(__tern_cmp_json "$f")','(__tern_cmp_items $hits)'}' >/dev/tty
end

function __tern_complete --description "Tab: completion in Tern's native list"
	set -l token (commandline -ct | string collect)
	set -l cands (complete -C (commandline -cp | string collect))
	if test (count $cands) -lt 2
		commandline -f complete
		return
	end
	set -l words (string replace -r -- '\t.*' '' $cands)
	set -l descs (string replace -r -- '^[^\t]*\t?' '' $cands)
	# The common prefix goes in first, when it extends the token as typed.
	set -l lcp $words[1]
	while test -n "$lcp"; and string match -rvq -- '^'(string escape --style=regex -- $lcp) $words
		set lcp (string sub -l (math (string length -- $lcp) - 1) -- $lcp)
	end
	set -l n (string length -- "$token")
	set -l shown ''
	set -l head (string sub -l $n -- "$lcp")
	if test (string length -- "$lcp") -gt $n; and test "$head" = "$token"
		set -l ext (__tern_cmp_quote $lcp $token)
		set shown (string sub -s (math (string length -- "$token") + 1) -- $ext)
		commandline -rt -- $ext
		set token $ext
		# fish redraws only after this function returns: show the prefix now,
		# so the list opens after it, and take it back before fish redraws.
		if test (commandline -C) -eq (string length -- (commandline | string collect))
			printf '%s' $shown >/dev/tty
		else
			set shown ''
		end
	end
	set -l command ''
	test (count (commandline -cpo)) -eq 0; and set command 1

	set __tern_cmp_id (math $__tern_cmp_id + 1)
	set -l id $__tern_cmp_id
	set __tern_cmp_words $words
	set __tern_cmp_names (string replace -r -- '(?<=.)/$' '' $words)
	set __tern_cmp_descs $descs
	set __tern_cmp_command $command
	set -l line (commandline | string collect)
	set -l cursor (string sub -l (commandline -C) -- "$line" | string collect | wc -c | string trim)
	set -l request '{"v":1,"id":'$id',"prefix":'(__tern_cmp_json "$token")',"line":'(__tern_cmp_json "$line")',"cursor":'$cursor','(__tern_cmp_items (seq (count $words)))',"find":true}'
	printf '\e_cmp;q;%s\e\\\\' $request >/dev/tty

	set -l answer (command sh -c $__tern_cmp_reader sh $id | string collect)
	set -l acked (string match -qr -- '\e_cmp;ok;'$id'\e\\\\' "$answer"; and echo 1)
	set -l reply
	if test -n "$acked"
		# The filter's finds are answered until the pick or none.
		set -l chunk $answer
		while not set reply (string match -r -- '\e_cmp;(pick|none);'$id';(.*?)\e\\\\' "$chunk")
			set -l find (string match -r -- '\e_cmp;find;'$id';(.*?)\e\\\\' "$chunk"); or break
			__tern_cmp_found $id $find[2]
			set chunk (command sh -c $__tern_cmp_reader sh $id 1 | string collect)
			set answer "$answer$chunk"
		end
	end
	printf '\e_cmp;end;%s\e\\\\' $id >/dev/tty
	if test -n "$shown"
		printf '\e[%dD\e[K' (string length --visible -- $shown) >/dev/tty
		commandline -f repaint
	end
	if test -z "$acked"
		commandline -f complete
		return
	end
	switch "$reply[2]"
		case pick
			set -l w (__tern_cmp_field "$reply[3]" w); or return
			set -l i (contains -i -- "$w" $__tern_cmp_names)
			set -l insert
			if test -n "$i"
				set w $words[$i]
				set insert (__tern_cmp_quote $w $token)
				string match -qr -- '[/=:@,]$' $w; or set insert "$insert "
			else
				set insert (__tern_cmp_quote $w $token)" "
			end
			commandline -rt -- $insert
		case none
			set -l q (__tern_cmp_field "$reply[3]" q); or return
			test "$q" = "$token"; or commandline -rt -- $q
	end
	# Keys typed before the list opened.
	set -l typed (string replace -ra -- '\e_[^\e]*\e\\\\' '' "$answer" | string replace -ra -- '\e\[[0-9;?]*[A-Za-z~]|[\x00-\x1f\x7f]' '' | string collect)
	test -n "$typed"; and commandline -i -- $typed
end

function __tern_cmp_install --on-event fish_prompt --description "Takes over Tab unless the user's configuration bound it"
	functions --erase __tern_cmp_install
	if bind --user \t >/dev/null 2>&1
		set --global _tern_complete_skip "Tab is bound: "(bind --user \t | string collect)
	else
		bind \t __tern_complete
		bind -M insert \t __tern_complete
	end
end
