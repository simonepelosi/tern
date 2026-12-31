# The PowerShell half of the terminal's shell integration, for Windows
# PowerShell 5.1 and PowerShell 7 (pwsh) on any system.
#
# The terminal starts PowerShell with `-NoExit -Command`, naming this file in
# KITTY_POWERSHELL_SCRIPT. The command runs once the user's profiles have been
# read, so the prompt they set up is the one wrapped. It reads this file as text
# and runs it as a script block rather than as a script, so the execution policy
# does not stand in the way, in a scope of its own: what the profiles set there
# (Set-StrictMode, $ErrorActionPreference) must not stop it halfway, and its
# own variables stay out of the session. Everything PowerShell calls later (the
# prompt, hooks, key handlers, functions) runs under the session's strict mode,
# so each turns it off for itself first.
#
# What is written to the terminal:
#
#   OSC 133;A;redraw=0 the prompt is starting; PSReadLine draws no prompt again
#                      when the window is resized, so the terminal reflows it
#   OSC 133;B          the prompt has been printed
#   OSC 133;C          a command is starting; its output follows (PSReadLine)
#   OSC 133;D;<status> a command finished with <status>
#   OSC 7              the working directory, as a file:// URL; a drive path is
#                      file://host/C:/dir, and only file system locations count
#   OSC 2              the window title: the directory, or the running command
#   CSI 5 SP q         the cursor is a bar while the prompt is up
#   CSI 2 SP q         the cursor is a block while a command runs
#
# `ssh` becomes a function that carries the terminal's terminfo entry to the
# host (see ../ssh/ssh.sh), unless the profiles defined one. Windows has no sh
# to run that with, and its ssh shares no connections: there, ssh runs with
# TERM=xterm-256color when TERM's entry is the terminal's own (in TERMINFO),
# which hosts don't have, and says so when TERM is xterm-kitty without its
# entry (TERMINFO unset, the entry gone from it).
#
# `tern`'s command line completes through the Tern that started the session,
# which names itself in TERN_EXE, and a line that starts with `?` asks omp
# through it.
#
# KITTY_SHELL_INTEGRATION turns each group off with no-prompt-mark, no-cwd,
# no-title, no-cursor and no-ssh. native-prompt=<style> has the shell report
# its state (status, environment variables named in TERN_PROMPT_ENV, …) before
# each prompt, and in a preset style the terminal draws the prompt in place of
# the profile's, over blank columns the prompt marks (see native-prompt.ps1,
# next to this file). The style can change at any prompt (TERN_PROMPT_FILE);
# `imported` (the user's own powerlevel10k configuration, which only zsh has)
# keeps the profile's prompt. no-prompt-mark leaves the prompt alone.
#
# TERN_PATH_PREPEND names directories (a PATH-style list) the terminal wants
# first on PATH: the profiles, which ran before this, may have put others
# first. It never reaches the programs the session starts.

Set-StrictMode -Off
$ErrorActionPreference = 'Continue'

$global:__ksi = @{
	marks   = $true
	cwd     = $true
	title   = $true
	cursor  = $true
	# The id of the last command in the session's history, to tell a prompt
	# after a command from one after an empty line; none before the first
	# prompt, whose history holds the command that ran this file.
	history = $null
	host    = if ($env:COMPUTERNAME) { $env:COMPUTERNAME } else { [System.Net.Dns]::GetHostName() }
	prompt  = $function:prompt
	readline = $null
	# The LocationChangedAction there was before ours, which ours runs first.
	location = $null
	# The status of the last command line, and what told it: $LASTEXITCODE
	# and the newest error at the prompt before.
	status  = 0
	code    = $global:LASTEXITCODE
	error   = $global:Error[0]
	# Whether PSReadLine is reading a line: a prompt drawn meanwhile redraws
	# the one that is up (InvokePrompt, Ctrl+L).
	reading = $false
	# Ours, to take the prompt back from a profile that replaces it later.
	self    = $null
	# The native prompt's style at startup, the columns its prompt takes
	# (TERN_PROMPT_COLUMNS), the environment variables it reports
	# (TERN_PROMPT_ENV), the file with the style to draw now
	# (TERN_PROMPT_FILE) and its script.
	native  = ''
	columns = "$env:TERN_PROMPT_COLUMNS"
	envNames = "$env:TERN_PROMPT_ENV"
	control = "$env:TERN_PROMPT_FILE"
	script  = $null
	# Whether to wrap ssh, and the script that does it.
	ssh     = $true
	sshScript = $null
	# One-time file holding OSC 7577 resume argv lines.
	resumeFile = "$env:TERN_RESUME_FILE"
	# ACP CLI capture script and stashed command for `__ksi_acp_run`.
	acpScript = $null
	acpCmd  = $null
	acpLast = $null
	# Environment variables temporarily overridden by `__ksi_hint` for the running command.
	hinted  = [System.Collections.ArrayList]::new()
}
# Set here, not in the literal: Windows PowerShell 5.1 cannot parse an entry
# whose value is an `if` without `else` when another entry follows.
if ($env:KITTY_POWERSHELL_SCRIPT) {
	$global:__ksi.script = [System.IO.Path]::Combine(
		[System.IO.Path]::GetDirectoryName($env:KITTY_POWERSHELL_SCRIPT), 'native-prompt.ps1')
	$global:__ksi.acpScript = [System.IO.Path]::Combine(
		[System.IO.Path]::GetDirectoryName($env:KITTY_POWERSHELL_SCRIPT), 'tern-acp.ps1')
	$global:__ksi.sshScript = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine(
		[System.IO.Path]::GetDirectoryName($env:KITTY_POWERSHELL_SCRIPT), '..', 'ssh', 'ssh.sh'))
}
foreach ($flag in -split "$env:KITTY_SHELL_INTEGRATION") {
	switch -Wildcard ($flag) {
		'no-prompt-mark' { $global:__ksi.marks = $false }
		'no-cwd' { $global:__ksi.cwd = $false }
		'no-title' { $global:__ksi.title = $false }
		'no-cursor' { $global:__ksi.cursor = $false }
		'no-ssh' { $global:__ksi.ssh = $false }
		'native-prompt=*' { $global:__ksi.native = $flag.Substring('native-prompt='.Length) }
	}
}
# The directories TERN_PATH_PREPEND names, first on PATH in their order and
# each once.
if ($env:TERN_PATH_PREPEND) {
	& {
		$sep = [System.IO.Path]::PathSeparator
		$first = @($env:TERN_PATH_PREPEND.Split($sep) | Where-Object { $_ } | Select-Object -Unique)
		$rest = @("$env:PATH".Split($sep) | Where-Object { $_ -and ($first -notcontains $_) })
		$env:PATH = ($first + $rest) -join $sep
	}
}
# Read once: what this session starts must not inherit them.
Remove-Item Env:KITTY_SHELL_INTEGRATION, Env:KITTY_POWERSHELL_SCRIPT, Env:TERN_PROMPT_COLUMNS, Env:TERN_PROMPT_ENV,
	Env:TERN_PROMPT_FILE, Env:TERN_PATH_PREPEND, Env:TERN_RESUME_FILE -ErrorAction Ignore

# An OSC sequence with its BEL terminator.
function global:__ksi_osc([string] $body) {
	"$([char]27)]$body$([char]7)"
}

# The window title sequence for `text`, without its control characters.
function global:__ksi_title([string] $text) {
	if (-not $global:__ksi.title) { return '' }
	__ksi_osc ('2;' + ($text -replace '[\x00-\x1F\x7F]', ''))
}

# The working directory as an OSC 7 sequence, or nothing outside the file system.
function global:__ksi_cwd {
	if (-not $global:__ksi.cwd) { return '' }
	$location = $executionContext.SessionState.Path.CurrentLocation
	if ($location.Provider.Name -ne 'FileSystem') { return '' }
	$path = $location.ProviderPath
	if ([System.IO.Path]::DirectorySeparatorChar -eq '\') {
		# C:\dir becomes /C:/dir and \\server\share //server/share.
		$path = $path.Replace('\', '/')
		if (-not $path.StartsWith('/')) { $path = '/' + $path }
	}
	$url = [Uri]::EscapeDataString($path).Replace('%2F', '/')
	__ksi_osc "7;file://$($global:__ksi.host)$url"
}

# PowerShell 7 calls LocationChangedAction the moment the location changes, so
# `cd dir; program` reports `dir` before the program starts rather than once it
# is done. Windows PowerShell 5.1 has no such hook and reports at the prompt.
if ($ExecutionContext.InvokeCommand.PSObject.Properties['LocationChangedAction']) {
	$global:__ksi.location = $ExecutionContext.InvokeCommand.LocationChangedAction
	$ExecutionContext.InvokeCommand.LocationChangedAction = {
		param($source, $change)
		if ($global:__ksi.location) { $global:__ksi.location.Invoke($source, $change) }
		Set-StrictMode -Off
		[Console]::Write((__ksi_cwd))
	}
}

# Restores or removes environment variables temporarily set by `__ksi_hint`.
function global:__ksi_unhint {
	Set-StrictMode -Off
	if ($global:__ksi.hinted.Count -eq 0) { return }
	for ($i = $global:__ksi.hinted.Count - 1; $i -ge 0; $i--) {
		$h = $global:__ksi.hinted[$i]
		if ($null -eq $h.Value) {
			Remove-Item -LiteralPath "Env:$($h.Name)" -ErrorAction Ignore
		} else {
			[System.Environment]::SetEnvironmentVariable($h.Name, $h.Value, 'Process')
		}
	}
	$global:__ksi.hinted.Clear()
}

# Sets `name` to `value` until the command is done, unless the lens that reads
# the command's output is off (`TERN_LENSES_OFF`); an empty `lens` never is.
function global:__ksi_set_hint([string] $lens, [string] $name, [string] $value) {
	if ($lens -and $lens -cin ("$env:TERN_LENSES_OFF" -split ' ')) { return }
	$prev = [System.Environment]::GetEnvironmentVariable($name, 'Process')
	[void]$global:__ksi.hinted.Add(@{ Name = $name; Value = $prev })
	[System.Environment]::SetEnvironmentVariable($name, $value, 'Process')
}

# With `TERN_LENSES=1`, temporarily sets pager and progress variables for `line`
# so the terminal can capture and render output natively.
function global:__ksi_hint([string] $line) {
	Set-StrictMode -Off
	__ksi_unhint
	if ($env:TERN_LENSES -ne '1') { return }
	$rest = $line.TrimStart()
	if ($rest -match '^&\s+(.+)$') {
		$rest = $Matches[1].TrimStart()
	}
	if (-not $rest -or $rest -match '[|;&<>]') { return }
	$tokens = [System.Collections.ArrayList]::new()
	$i = 0
	while ($i -lt $rest.Length) {
		while ($i -lt $rest.Length -and [char]::IsWhiteSpace($rest[$i])) { $i++ }
		if ($i -ge $rest.Length) { break }
		$q = $rest[$i]
		if ($q -eq '"' -or $q -eq "'") {
			$i++
			$start = $i
			while ($i -lt $rest.Length -and $rest[$i] -ne $q) { $i++ }
			[void]$tokens.Add($rest.Substring($start, $i - $start))
			if ($i -lt $rest.Length) { $i++ }
		} else {
			$start = $i
			while ($i -lt $rest.Length -and -not [char]::IsWhiteSpace($rest[$i])) { $i++ }
			[void]$tokens.Add($rest.Substring($start, $i - $start))
		}
	}
	if ($tokens.Count -eq 0) { return }
	$idx = 0
	$wrappers = @('sudo', 'env', 'time', 'command', 'nice', 'nohup')
	while ($idx -lt $tokens.Count) {
		$w = [string]$tokens[$idx]
		if ($w -in $wrappers) {
			$idx++
			while ($idx -lt $tokens.Count -and ([string]$tokens[$idx]).StartsWith('-')) { $idx++ }
		} elseif ($w -cmatch '^[A-Za-z_][A-Za-z0-9_]*=') {
			$idx++
		} else {
			break
		}
	}
	if ($idx -ge $tokens.Count) { return }
	$rawProg = [string]$tokens[$idx]
	$idx++
	$parts = $rawProg -split '[\\/]'
	$prog = $parts[$parts.Length - 1] -replace '(?i)\.exe$', ''
	$prog = $prog.ToLowerInvariant()
	$isUnix = [System.IO.Path]::DirectorySeparatorChar -eq '/'
	switch ($prog) {
		'git' {
			while ($idx -lt $tokens.Count -and ([string]$tokens[$idx]).StartsWith('-')) {
				$opt = [string]$tokens[$idx]
				if ($opt -ceq '-p' -or $opt -ceq '--paginate') { return }
				if ($opt -ceq '-C' -or $opt -ceq '-c') { $idx++ }
				$idx++
			}
			if ($idx -ge $tokens.Count) { return }
			$verb = ([string]$tokens[$idx]).ToLowerInvariant()
			$idx++
			if ($verb -eq 'diff') {
				$noExt = $false
				for ($j = $idx; $j -lt $tokens.Count; $j++) {
					if ([string]$tokens[$j] -ceq '--no-ext-diff') { $noExt = $true; break }
				}
				if (-not $noExt) {
					if ($env:GIT_EXTERNAL_DIFF) { return }
					$savedCode = $global:LASTEXITCODE
					$external = ''
					try { $external = -join (& git config --get diff.external 2>$null) } catch {}
					$global:LASTEXITCODE = $savedCode
					if ($external.Trim()) { return }
				}
				__ksi_set_hint 'git.diff' 'GIT_PAGER' 'cat'
			} elseif ($verb -in @('log', 'show', 'branch', 'tag', 'stash', 'reflog', 'blame', 'shortlog')) {
				__ksi_set_hint "git.$verb" 'GIT_PAGER' 'cat'
			} elseif ($verb -eq 'grep') {
				__ksi_set_hint 'search.grep' 'GIT_PAGER' 'cat'
			} elseif ($verb -in @('ls-files', 'ls-tree')) {
				__ksi_set_hint 'git.files' 'GIT_PAGER' 'cat'
			}
		}
		'jj' {
			$jjValued = @('-R', '--repository', '--at-op', '--at-operation', '--config', '--config-file', '--color')
			while ($idx -lt $tokens.Count -and ([string]$tokens[$idx]).StartsWith('-')) {
				$opt = [string]$tokens[$idx]
				if ($opt -ceq '--') { $idx++; break }
				if ($opt -cin $jjValued) { $idx++ }
				$idx++
			}
			if ($idx -ge $tokens.Count) { return }
			$verb = ([string]$tokens[$idx]).ToLowerInvariant()
			if ($verb -in @('st', 'status', 'log', 'diff') -and ($isUnix -or (Get-Command cat -CommandType Application -ErrorAction Ignore))) {
				$lens = if ($verb -eq 'st') { 'jj.status' } else { "jj.$verb" }
				__ksi_set_hint $lens 'JJ_PAGER' 'cat'
			}
		}
		'gh' {
			if ($isUnix -or (Get-Command cat -CommandType Application -ErrorAction Ignore)) {
				$lens = switch (($tokens | Select-Object -Skip $idx -First 2) -join ' ') {
					{ $_ -in @('pr list', 'issue list', 'run list', 'repo list', 'release list') } { 'gh.list' }
					{ $_ -in @('pr view', 'issue view', 'run view', 'pr checks') } { 'gh.view' }
				}
				__ksi_set_hint $lens 'GH_PAGER' 'cat'
			}
		}
		'bat' { __ksi_set_hint 'view.file' 'BAT_PAGING' 'never' }
		'docker' {
			$first = if ($idx -lt $tokens.Count) { ([string]$tokens[$idx]).ToLowerInvariant() } else { '' }
			$second = if ($idx + 1 -lt $tokens.Count) { ([string]$tokens[$idx + 1]).ToLowerInvariant() } else { '' }
			if ($first -eq 'build' -or (($first -in @('compose', 'buildx')) -and $second -eq 'build')) {
				__ksi_set_hint 'docker.build' 'BUILDKIT_PROGRESS' 'plain'
			}
		}
		'man' { if ($isUnix) { __ksi_set_hint 'docs.man' 'MANPAGER' 'cat' } }
		'systemctl' { if ($isUnix) { __ksi_set_hint 'docs.systemd' 'SYSTEMD_PAGER' 'cat' } }
		'journalctl' { if ($isUnix) { __ksi_set_hint 'docs.systemd' 'SYSTEMD_PAGER' 'cat' } }
		'aws' { if ($isUnix) { __ksi_set_hint 'cloud.json' 'AWS_PAGER' '' } }
		'psql' { if ($isUnix) { __ksi_set_hint 'view.sql' 'PSQL_PAGER' 'cat' } }
		'ls' { if ($isUnix) { __ksi_set_hint 'files.ls' 'CLICOLOR' '1' } }
	}
}

function global:prompt {
	$ok = $?
	# Before reading $LASTEXITCODE, which strict mode refuses until a program
	# has run.
	Set-StrictMode -Off
	$code = $global:LASTEXITCODE
	$failure = $global:Error[0]
	try { __ksi_unhint } catch {}
	$esc = [char]27
	$done = ''
	$out = ''
	$entry = Get-History -Count 1
	$id = if ($entry) { $entry.Id } else { 0 }
	# A command line ran since the last prompt: not before the first one, nor
	# after an empty line or Ctrl+C, and not when PSReadLine redraws.
	$ran = $null -ne $global:__ksi.history -and $id -ne $global:__ksi.history
	if ($ran) {
		# $? tells whether the line failed. $LASTEXITCODE is the status of the
		# last program, which may have run lines ago: it is the line's when it
		# changed, or when no cmdlet failed since the last prompt (the error a
		# failed program raises under $PSNativeCommandUseErrorActionPreference
		# is no cmdlet's).
		$cmdlet = $null -ne $failure -and -not [object]::ReferenceEquals($failure, $global:__ksi.error) -and
			-not ($failure.Exception -and $failure.Exception.GetType().Name -eq 'NativeCommandExitException')
		$global:__ksi.status = if ($ok) {
			0
		} elseif ($code -is [int] -and $code -ne 0 -and ($code -ne $global:__ksi.code -or -not $cmdlet)) {
			$code
		} else {
			1
		}
		if ($global:__ksi.marks) { $done = __ksi_osc "133;D;$($global:__ksi.status)" }
	}
	$global:__ksi.history = $id
	$global:__ksi.code = $code
	if ($global:__ksi.marks) { $out += __ksi_osc '133;A;redraw=0' }
	$out += __ksi_cwd
	$out += __ksi_title $executionContext.SessionState.Path.CurrentLocation.Path
	if ($global:__ksi.cursor) { $out += "$esc[5 q" }
	if ($global:__npp -and -not $global:__ksi.reading) {
		# A new prompt's state goes out ahead of the prompt, not in it:
		# PSReadLine redraws the prompt that is up (InvokePrompt, Ctrl+L) from
		# the string alone, and the terminal keeps the bar it has. Reading the
		# style also decides who draws this prompt.
		[Console]::Write($done + (__npp_state $ran $entry))
		$done = ''
	}
	if ($global:__npp -and $null -ne $global:__npp.blank) {
		# The terminal draws the prompt over these columns.
		$out += $global:__npp.blank
		$global:LASTEXITCODE = $code
	} else {
		# The user's prompt sees the status of the command the way it ended.
		$global:LASTEXITCODE = $code
		if (-not $ok) { Write-Error 'failure' -ErrorAction Ignore }
		$out += -join $global:__ksi.prompt.Invoke()
	}
	if ($global:__ksi.marks) { $out += __ksi_osc '133;B' }
	# Read last: the user's prompt may have failed somewhere too.
	$global:__ksi.error = $global:Error[0]
	$done + $out
}
$global:__ksi.self = $function:prompt

# PSReadLine reads each command line through this function: the line is
# reported as it is accepted, before PowerShell runs it.
if (Get-Command PSConsoleHostReadLine -CommandType Function -ErrorAction Ignore) {
	$global:__ksi.readline = $function:PSConsoleHostReadLine
	function global:PSConsoleHostReadLine {
		Set-StrictMode -Off
		$global:__ksi.reading = $true
		try {
			$line = -join $global:__ksi.readline.Invoke()
		} finally {
			$global:__ksi.reading = $false
		}
		# A prompt defined while the line was read (a profile that sets up its
		# prompt framework once idle) is the user's: the native prompt stays.
		if ($global:__npp -and -not [object]::ReferenceEquals($function:prompt, $global:__ksi.self)) {
			$global:__ksi.prompt = $function:prompt
			$function:global:prompt = $global:__ksi.self
		}
		# Whatever goes wrong reporting the line, the line itself must get through
		# (.NET Framework's EscapeDataString refuses one over 32766 characters).
		if ($line.Trim()) {
			try {
				$out = ''
				if ($global:__ksi.marks) {
					$out += __ksi_osc ('133;C;cmdline_url=' + [Uri]::EscapeDataString($line))
				}
				$out += __ksi_title $line
				if ($global:__ksi.cursor) { $out += "$([char]27)[2 q" }
				[Console]::Write($out)
			} catch {}
			if ($env:TERN_ACP -and (Get-Command __ksi_acp_resolve -CommandType Function -ErrorAction Ignore)) {
				$acp = $null
				try { $acp = __ksi_acp_resolve $line } catch {}
				if ($acp) {
					$global:__ksi.acpCmd = $acp
					$global:__ksi.acpLast = $line
					return '__ksi_acp_run'
				}
			}
			try { __ksi_hint $line } catch {}
		}
		$line
	}
}

# A line that starts with `?` asks omp instead of running (`tern ask`, see
# app/tern/src/ask.rs). Enter on it runs nothing: the line stays on screen
# as typed and goes to history, the exchange follows as its output, between
# the marks of a command's start and end, and PSReadLine draws a new prompt
# under it whose line is the command the user took from the answer, if any.
# omp hears the last command and the status it left. Enter is taken over only
# while it runs AcceptLine or ValidateAndAcceptLine, which any other line
# still goes to.
#
# The line stays as a question, not as code: Enter writes it again where
# PSReadLine drew it, the `?` bold in the palette's magenta and the rest in
# italics, and erases the prediction after it (a line of several lines, with
# PSReadLine's continuation prompts, stays as drawn). While it is typed,
# PSReadLine colors it as code: it has no way to style a line by its text.
function global:__ksi_ask([string] $line) {
	Set-StrictMode -Off
	$readline = [Microsoft.PowerShell.PSConsoleReadLine]
	$readline::AddToHistory($line)
	$head = ''
	if ($line -match '^(\s*)\?([^\n]*)$') {
		$esc = [char]27
		$readline::SetCursorPosition(0)
		$head = "$($Matches[1])$esc[1;35m?$esc[22;39m$esc[3m$($Matches[2])$esc[23m$esc[J"
	} else {
		$readline::SetCursorPosition($line.Length)
	}
	$last = (Get-History -Count 1).CommandLine
	if ($last -eq '__ksi_acp_run' -and $global:__ksi.acpLast) { $last = $global:__ksi.acpLast }
	$out = [System.IO.Path]::GetTempFileName()
	$head += "`r`n"
	if ($global:__ksi.marks) { $head += __ksi_osc ('133;C;cmdline_url=' + [Uri]::EscapeDataString($line)) }
	[Console]::Write($head + (__ksi_title $line))
	# Its location, which omp works in: `cd` leaves PowerShell's process, which
	# `tern ask` would start in, where the pane started.
	$cwd = $executionContext.SessionState.Path.CurrentFileSystemLocation.ProviderPath
	$argv = @('ask', '--shell', 'powershell', '--status', "$($global:__ksi.status)", '--cwd', $cwd, '--out', $out)
	if ($last) { $argv += @('--last', $last) }
	$argv += @('--', ($line -replace '^\s*\?', ''))
	# Not `&`: from a key handler, PowerShell would collect its output and the
	# terminal would never reach it.
	$start = [System.Diagnostics.ProcessStartInfo]::new($env:TERN_EXE)
	$start.UseShellExecute = $false
	if ($null -ne $start.ArgumentList) {
		foreach ($arg in $argv) { $start.ArgumentList.Add($arg) }
	} else {
		# .NET Framework (Windows PowerShell) takes one command line.
		$start.Arguments = ($argv | ForEach-Object {
			'"' + ($_ -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
		}) -join ' '
	}
	$code = 1
	try {
		$process = [System.Diagnostics.Process]::Start($start)
		$process.WaitForExit()
		$code = $process.ExitCode
	} catch {}
	$tail = ''
	if ($global:__ksi.marks) { $tail += __ksi_osc "133;D;$code" }
	$tail += __ksi_title $executionContext.SessionState.Path.CurrentLocation.Path
	# The native prompt's next bar: the one the `?` line showed stays there.
	if ($global:__npp) {
		$status = $global:__ksi.status
		$global:__ksi.status = $code
		$tail += __npp_state $false $null
		$global:__ksi.status = $status
	}
	[Console]::Write($tail)
	$taken = ''
	try { $taken = [System.IO.File]::ReadAllText($out) } catch {}
	Remove-Item -LiteralPath $out -ErrorAction Ignore
	$readline::InvokePrompt($null, [Console]::CursorTop)
	$readline::Replace(0, $line.Length, $taken)
}

if ($env:TERN_EXE -and (Get-Command Set-PSReadLineKeyHandler -ErrorAction Ignore)) {
	# Not `-Chord Enter`: PSReadLine 2.0, the one Windows PowerShell ships,
	# lacks it and prints the binding error over every new pane.
	$global:__ksi.accept = (Get-PSReadLineKeyHandler -Bound | Where-Object Key -eq 'Enter' | Select-Object -First 1).Function
	if ($global:__ksi.accept -in 'AcceptLine', 'ValidateAndAcceptLine') {
		Set-PSReadLineKeyHandler -Chord Enter -BriefDescription TernAsk `
			-Description 'Asks omp a line that starts with ?, accepts any other' -ScriptBlock {
			param($key, $arg)
			Set-StrictMode -Off
			$line = $null
			$cursor = $null
			[Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref] $line, [ref] $cursor)
			if ($line -match '^\s*\?') {
				__ksi_ask $line
			} elseif ($global:__ksi.accept -eq 'ValidateAndAcceptLine') {
				[Microsoft.PowerShell.PSConsoleReadLine]::ValidateAndAcceptLine($key, $arg)
			} else {
				[Microsoft.PowerShell.PSConsoleReadLine]::AcceptLine($key, $arg)
			}
		}
	}
}

# The native prompt; it reads the integration's state. The terminal puts the
# state it reports, and a bar in a preset style, on the prompt that OSC 133;A
# starts.
if ($global:__ksi.native -and $global:__ksi.marks -and $global:__ksi.script -and
	[System.IO.File]::Exists($global:__ksi.script)) {
	& ([scriptblock]::Create([System.IO.File]::ReadAllText($global:__ksi.script))) $global:__ksi.native `
		$global:__ksi.columns $global:__ksi.envNames $global:__ksi.control
}

# ssh through ssh.sh where there is a sh, else (Windows) with TERM replaced by
# one hosts know when TERM's entry is the terminal's own.
if ($global:__ksi.ssh -and -not (Get-Command ssh -CommandType Function, Alias -ErrorAction Ignore)) {
	function global:ssh {
		Set-StrictMode -Off
		$script = $global:__ksi.sshScript
		if ([System.IO.Path]::DirectorySeparatorChar -eq '/' -and $script -and [System.IO.File]::Exists($script)) {
			& sh $script @args
			return
		}
		$exe = Get-Command ssh -CommandType Application -ErrorAction Stop | Select-Object -First 1
		$term = $env:TERM
		if (-not ($term -and $env:TERMINFO -and
			[System.IO.File]::Exists([System.IO.Path]::Combine($env:TERMINFO, $term.Substring(0, 1), $term)))) {
			# Another terminal's TERM is not this function's to change.
			if ($term -cne 'xterm-kitty') {
				& $exe @args
				return
			}
			[Console]::Error.WriteLine("ssh: no $term terminfo entry in TERMINFO; using TERM=xterm-256color")
		}
		$env:TERM = 'xterm-256color'
		try {
			& $exe -o 'SendEnv COLORTERM TERM_PROGRAM TERM_PROGRAM_VERSION' @args
		} finally {
			$env:TERM = $term
		}
	}
}

# With `TERN_ACP` set (Tern's executable), ACP agent CLIs open as ACP chats
# through `tern acp`, unless the profiles defined a function or alias of that
# name.
if ($env:TERN_ACP) {
	foreach ($cli in 'claude', 'codex', 'copilot', 'agy', 'vibe', 'opencode', 'pi') {
		if (Get-Command $cli -CommandType Function, Alias -ErrorAction Ignore) { continue }
		Set-Item "function:global:$cli" ([scriptblock]::Create(@"
if (`$env:TERN_ACP -and (Get-Command `$env:TERN_ACP -CommandType Application -ErrorAction Ignore)) {
	& `$env:TERN_ACP acp '--typed=$cli' @args
} else {
	& (Get-Command '$cli' -CommandType Application -ErrorAction Stop)[0] @args
}
"@))
	}
	if ($global:__ksi.acpScript -and [System.IO.File]::Exists($global:__ksi.acpScript)) {
		& ([scriptblock]::Create([System.IO.File]::ReadAllText($global:__ksi.acpScript)))
	}
}

# `tern`'s command line completes through the Tern that started this session:
# `$env:TERN_EXE __complete WORD…` (protocol: app/tern/src/completion.rs).
# An empty word goes as `""`, which Windows PowerShell would drop otherwise.
# With no candidate to show PowerShell completes paths (`:files`, `:dirs`);
# `:line N` completes the words from the Nth on as a command line.
if ($env:TERN_EXE) {
	Register-ArgumentCompleter -Native -CommandName 'tern', 'tern.exe', 'tern.com' -ScriptBlock {
		param($wordToComplete, $commandAst, $cursorPosition)
		Set-StrictMode -Off
		$elements = @($commandAst.CommandElements)
		$words = @(foreach ($element in $elements | Select-Object -Skip 1) {
			if ($element.Extent.EndOffset -ge $cursorPosition) { break }
			$text = if ($element -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
				$element.Value
			} else {
				$element.Extent.Text
			}
			if ($text) { $text } else { '""' }
		})
		$words += if ($wordToComplete) { $wordToComplete } else { '""' }
		$at = $null
		$out = try { & $env:TERN_EXE __complete @words 2>$null } catch { @() }
		$results = @(foreach ($rec in $out) {
			if ($rec.StartsWith(':line ')) { $at = [int]$rec.Substring(6); continue }
			$group, $word, $about = $rec -split "`t", 3
			if ($null -eq $about -or -not $word.StartsWith($wordToComplete, [StringComparison]::OrdinalIgnoreCase)) {
				continue
			}
			$kind = switch ($group) {
				'options' { 'ParameterName' }
				'commands' { 'Command' }
				default { 'ParameterValue' }
			}
			$text = if ($word -match '[\s''"`$@#;,(){}|&<>]') { "'" + $word.Replace("'", "''") + "'" } else { $word }
			[System.Management.Automation.CompletionResult]::new($text, $word, $kind, $(if ($about) { $about } else { $word }))
		})
		if ($null -ne $at) {
			$start = $commandAst.Extent.StartOffset
			$from = if ($at + 1 -lt $elements.Count) {
				$elements[$at + 1].Extent.StartOffset - $start
			} else {
				$cursorPosition - $start - $wordToComplete.Length
			}
			$line = $commandAst.Extent.Text.PadRight($cursorPosition - $start).Substring($from, $cursorPosition - $start - $from)
			return (TabExpansion2 -inputScript $line -cursorColumn $line.Length).CompletionMatches
		}
		$results
	}
}

# Run the OSC 7577 resume command once, after profiles and PATH setup, directly
# on the console host (outside `prompt`, whose stdout is captured as prompt text).
if ($global:__ksi.resumeFile) {
	$resumeFile = $global:__ksi.resumeFile
	$global:__ksi.resumeFile = ''
	if (Test-Path -LiteralPath $resumeFile) {
		try {
			$resumeArgs = [System.IO.File]::ReadAllLines($resumeFile)
		} catch {
			$resumeArgs = @()
		}
		Remove-Item -LiteralPath $resumeFile -Force -ErrorAction Ignore
		if ($resumeArgs.Length -gt 0) {
			$resumeProg = $resumeArgs[0]
			$resumeRest = if ($resumeArgs.Length -gt 1) {
				$resumeArgs[1..($resumeArgs.Length - 1)]
			} else {
				@()
			}
			$resumeCmd = Get-Command -Name $resumeProg -CommandType Application -ErrorAction Ignore |
				Select-Object -First 1
			if ($resumeCmd) {
				$line = ($resumeArgs -join ' ')
				$esc = [char]27
				$head = ''
				if ($global:__ksi.marks) { $head += __ksi_osc ('133;C;cmdline_url=' + [Uri]::EscapeDataString($line)) }
				# Keep the restored title until the resumed program sets its own.
				if ($global:__ksi.cursor) { $head += "$esc[2 q" }
				if ($head) { [Console]::Write($head) }
				& $resumeCmd.Source @resumeRest
				$code = if ($?) {
					0
				} elseif ($null -ne $global:LASTEXITCODE) {
					[int]$global:LASTEXITCODE
				} else {
					1
				}
				$tail = ''
				if ($global:__ksi.marks) { $tail += __ksi_osc "133;D;$code" }
				$tail += __ksi_title $executionContext.SessionState.Path.CurrentLocation.Path
				if ($global:__ksi.cursor) { $tail += "$esc[5 q" }
				if ($tail) { [Console]::Write($tail) }
				$global:__ksi.status = $code
			}
		}
	}
}
