# Intercepts typed ACP agent CLIs (`claude`, `codex`, `copilot`, `agy`, `vibe`,
# `opencode`, `pi`) in
# `PSConsoleHostReadLine` using PowerShell's AST parser so aliases, wrapper
# functions, `claude.exe` / `.cmd`, `& (Get-Command claude -CommandType
# Application)`, leading `$env:VAR = ...;` assignments and absolute paths open
# in Tern's ACP chat instead of bypassing the wrapper functions in
# kitty-integration.ps1. Loaded by kitty-integration.ps1 when `$env:TERN_ACP`
# is set. Works in both Windows PowerShell 5.1 and PowerShell 7 (pwsh).
#
# Original lines stay on screen, in PSReadLine history and in OSC 133;C
# verbatim; `PSConsoleHostReadLine` returns `__ksi_acp_run`, which runs the
# resolved command as a normal top-level command so console I/O, Ctrl+C,
# `$LASTEXITCODE` and OSC 133;D work natively without leaking alias/function
# secrets.

Set-StrictMode -Off

# Returns the built-in CLI id (`claude`, `codex`, `copilot`, `agy`, `vibe`,
# `opencode`, `pi`) when `$name` names one directly or with a Windows executable
# extension, or — every built-in but `vibe`, `opencode` and `pi`, whose explicit
# paths run as typed — as a rooted path;
# `$null` otherwise. Sets `$isDirect` to `$true` only for a bare name with no
# path or extension.
function global:__ksi_acp_match_cli([string] $name, [ref] $isDirect) {
	Set-StrictMode -Off
	$isDirect.Value = $false
	if (-not $name) { return $null }
	$lower = $name.ToLowerInvariant()
	if ($lower -in 'claude', 'codex', 'copilot', 'agy', 'vibe', 'opencode', 'pi') {
		$isDirect.Value = $true
		return $lower
	}
	if ($lower -match '^(claude|codex|copilot|agy|vibe|opencode|pi)\.(exe|cmd|bat)$') {
		return $Matches[1]
	}
	# No `vibe`, `opencode` or `pi` by rooted path: the fallback would run the bare
	# name PATH resolves, not the binary an explicit path names.
	if ([System.IO.Path]::IsPathRooted($name)) {
		$leaf = [System.IO.Path]::GetFileName($name).ToLowerInvariant()
		if ($leaf -match '^(claude|codex|copilot|agy)(\.(exe|cmd|bat))?$') {
			return $Matches[1]
		}
	}
	$null
}

# Recognizes `(Get-Command <cli> -CommandType Application)` (and `[0]` or
# `gcm` / `-Type` variants), the PowerShell idiom for `command <cli>`.
function global:__ksi_acp_get_command_cli($expr) {
	Set-StrictMode -Off
	if ($expr -is [System.Management.Automation.Language.IndexExpressionAst]) {
		$idx = $expr.Index
		if (-not ($idx -is [System.Management.Automation.Language.ConstantExpressionAst] -and $idx.Value -eq 0)) {
			return $null
		}
		$expr = $expr.Target
	}
	if (-not ($expr -is [System.Management.Automation.Language.ParenExpressionAst])) {
		return $null
	}
	$pipe = $expr.Pipeline
	if (-not ($pipe -is [System.Management.Automation.Language.PipelineAst]) -or $pipe.PipelineElements.Count -ne 1) {
		return $null
	}
	$cmd = $pipe.PipelineElements[0]
	if (-not ($cmd -is [System.Management.Automation.Language.CommandAst]) -or $cmd.Redirections.Count -ne 0) {
		return $null
	}
	$elems = $cmd.CommandElements
	if ($elems.Count -lt 2) { return $null }
	$head = $elems[0]
	if (-not ($head -is [System.Management.Automation.Language.StringConstantExpressionAst])) {
		return $null
	}
	$headName = $head.Value.ToLowerInvariant()
	if ($headName -ne 'get-command' -and $headName -ne 'gcm') { return $null }
	$target = $null
	$sawApp = $false
	for ($i = 1; $i -lt $elems.Count; $i++) {
		$el = $elems[$i]
		if ($el -is [System.Management.Automation.Language.CommandParameterAst]) {
			$pname = $el.ParameterName.ToLowerInvariant()
			if ($pname -in 'commandtype', 'type') {
				$arg = $el.Argument
				if ($null -eq $arg) {
					$i++
					if ($i -ge $elems.Count) { return $null }
					$arg = $elems[$i]
				}
				if ($arg -is [System.Management.Automation.Language.StringConstantExpressionAst] -and
					$arg.Value.ToLowerInvariant() -eq 'application') {
					$sawApp = $true
					continue
				}
				return $null
			}
			if ($pname -eq 'name') {
				$arg = $el.Argument
				if ($null -eq $arg) {
					$i++
					if ($i -ge $elems.Count) { return $null }
					$arg = $elems[$i]
				}
				if ($null -ne $target -or -not ($arg -is [System.Management.Automation.Language.StringConstantExpressionAst])) {
					return $null
				}
				$target = $arg.Value
				continue
			}
			if ($pname -in 'erroraction', 'ea') {
				if ($null -eq $el.Argument) { $i++ }
				continue
			}
			return $null
		}
		if ($null -eq $target -and $el -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
			$target = $el.Value
			continue
		}
		return $null
	}
	if (-not $sawApp -or -not $target) { return $null }
	$direct = $false
	__ksi_acp_match_cli $target ([ref]$direct)
}

# Extracts leading `$env:VAR = ...` assignments and the final single-command
# `CommandAst` from a `ScriptBlockAst`, or returns `$null` for anything else
# (pipes, redirects, control flow, dot-sourcing, `$env:TERN_TSP = '0'`).
function global:__ksi_acp_extract_block($blockAst, [bool] $allowTryFinally) {
	Set-StrictMode -Off
	if ($null -eq $blockAst) { return $null }
	if ($null -ne $blockAst.BeginBlock -or $null -ne $blockAst.ProcessBlock -or
		$null -ne $blockAst.DynamicParamBlock) {
		return $null
	}
	if ($null -ne $blockAst.ParamBlock -and $blockAst.ParamBlock.Parameters.Count -gt 0) {
		return $null
	}
	if ($null -eq $blockAst.EndBlock -or $blockAst.EndBlock.Statements.Count -eq 0) {
		return $null
	}
	$stmts = $blockAst.EndBlock.Statements
	$envs = @()
	for ($i = 0; $i -lt $stmts.Count - 1; $i++) {
		$s = $stmts[$i]
		if (-not ($s -is [System.Management.Automation.Language.AssignmentStatementAst])) {
			return $null
		}
		if ($s.Operator -ne [System.Management.Automation.Language.TokenKind]::Equals) {
			return $null
		}
		if (-not ($s.Left -is [System.Management.Automation.Language.VariableExpressionAst])) {
			return $null
		}
		$vp = $s.Left.VariablePath
		if (-not $vp.IsDriveQualified -or $vp.DriveName -ine 'env') {
			return $null
		}
		$envName = $vp.UserPath.Substring(4)
		if ($envName -ieq 'TERN_TSP') {
			$rhs = $s.Right.Extent.Text.Trim()
			if ($rhs -in '0', "'0'", '"0"') { return $null }
		}
		$envs += @{ Name = $envName; Text = $s.Extent.Text }
	}
	$last = $stmts[$stmts.Count - 1]
	if ($allowTryFinally -and $last -is [System.Management.Automation.Language.TryStatementAst]) {
		if ($last.CatchClauses.Count -ne 0 -or $null -eq $last.Body -or $last.Body.Statements.Count -ne 1) {
			return $null
		}
		$last = $last.Body.Statements[0]
	}
	if (-not ($last -is [System.Management.Automation.Language.PipelineAst]) -or $last.PipelineElements.Count -ne 1) {
		return $null
	}
	$cmd = $last.PipelineElements[0]
	if (-not ($cmd -is [System.Management.Automation.Language.CommandAst]) -or $cmd.Redirections.Count -ne 0) {
		return $null
	}
	if ($cmd.InvocationOperator -eq [System.Management.Automation.Language.TokenKind]::Dot) {
		return $null
	}
	if ($cmd.CommandElements.Count -eq 0) { return $null }
	@{ Envs = $envs; Cmd = $cmd }
}

# Resolves command line `$line` into a PowerShell script string running
# `$env:TERN_ACP acp --typed=<cli> ...` when `$line` invokes a built-in agent
# CLI and would otherwise bypass our wrapper function; returns `$null` to leave
# the line untouched.
function global:__ksi_acp_resolve([string] $line) {
	Set-StrictMode -Off
	if (-not $env:TERN_ACP -or -not (Get-Command $env:TERN_ACP -CommandType Application -ErrorAction SilentlyContinue)) {
		return $null
	}
	if (-not $line -or -not $line.Trim()) { return $null }
	$tokens = $null
	$errors = $null
	$ast = [System.Management.Automation.Language.Parser]::ParseInput($line, [ref]$tokens, [ref]$errors)
	if ($errors.Count -gt 0) { return $null }

	$top = __ksi_acp_extract_block $ast $false
	if ($null -eq $top) { return $null }

	$topEnvs = @($top.Envs)
	$fnEnvs = @()
	$cmd = $top.Cmd
	$argTexts = @()
	if ($cmd.CommandElements.Count -gt 1) {
		for ($i = 1; $i -lt $cmd.CommandElements.Count; $i++) {
			$argTexts += $cmd.CommandElements[$i].Extent.Text
		}
	}
	$rewrote = $topEnvs.Count -gt 0
	$seen = @{}
	$depth = 0
	$cli = $null

	while ($depth -lt 8) {
		$first = $cmd.CommandElements[0]
		$fromGcm = __ksi_acp_get_command_cli $first
		if ($fromGcm) {
			$cli = $fromGcm
			$rewrote = $true
			break
		}
		if (-not ($first -is [System.Management.Automation.Language.StringConstantExpressionAst])) {
			return $null
		}
		$name = $first.Value
		if (-not $name) { return $null }
		$key = $name.ToLowerInvariant()
		$hasPath = $name.IndexOfAny([char[]]@('/', '\')) -ge 0 -or $name.Contains(':')

		if (-not $hasPath -and -not $seen.ContainsKey($key)) {
			$aliasCmd = Get-Command $name -CommandType Alias -ErrorAction SilentlyContinue | Select-Object -First 1
			if ($aliasCmd) {
				$seen[$key] = $true
				$depth++
				$rewrote = $true
				$def = $aliasCmd.Definition
				if (-not $def) { return $null }
				$t2 = $null; $e2 = $null
				$a2 = [System.Management.Automation.Language.Parser]::ParseInput(
					"& '" + $def.Replace("'", "''") + "'", [ref]$t2, [ref]$e2)
				if ($e2.Count -gt 0) { return $null }
				$cmd = $a2.EndBlock.Statements[0].PipelineElements[0]
				continue
			}

			$fnCmd = Get-Command $name -CommandType Function -ErrorAction SilentlyContinue | Select-Object -First 1
			if ($fnCmd) {
				$defText = $fnCmd.Definition
				if ($defText -and $defText.TrimStart().StartsWith('if ($env:TERN_ACP -and (Get-Command $env:TERN_ACP')) {
					if (-not $rewrote) { return $null }
					$cli = $key
					break
				}
				$fnAst = $fnCmd.ScriptBlock.Ast
				$bodyAst = if ($fnAst -is [System.Management.Automation.Language.FunctionDefinitionAst]) {
					$fnAst.Body
				} else {
					$fnAst
				}
				$extracted = __ksi_acp_extract_block $bodyAst $true
				if ($null -eq $extracted) { return $null }
				$fnCmdAst = $extracted.Cmd
				$fnElems = $fnCmdAst.CommandElements
				$fnArgs = @()
				$lastIdx = $fnElems.Count - 1
				$forwardsArgs = $false
				if ($lastIdx -ge 1) {
					$lastEl = $fnElems[$lastIdx]
					if ($lastEl -is [System.Management.Automation.Language.VariableExpressionAst] -and
						$lastEl.Splatted -and $lastEl.VariablePath.UserPath -ieq 'args') {
						$forwardsArgs = $true
						$lastIdx--
					}
				}
				if (-not $forwardsArgs -and $argTexts.Count -gt 0) { return $null }
				for ($j = 1; $j -le $lastIdx; $j++) {
					$txt = $fnElems[$j].Extent.Text
					if ($txt -imatch '\$args\b|@args\b') { return $null }
					$fnArgs += $txt
				}
				$fnEnvs += $extracted.Envs
				$argTexts = $fnArgs + $argTexts
				$seen[$key] = $true
				$depth++
				$rewrote = $true
				$cmd = $fnCmdAst
				continue
			}
		}

		$isDirect = $false
		$matched = __ksi_acp_match_cli $name ([ref]$isDirect)
		if (-not $matched) { return $null }
		$cli = $matched
		if (-not $isDirect) { $rewrote = $true }
		break
	}

	if (-not $cli) { return $null }
	if (-not $rewrote) {
		$existing = Get-Command $cli -CommandType Function -ErrorAction SilentlyContinue | Select-Object -First 1
		if ($existing -and $existing.Definition.TrimStart().StartsWith('if ($env:TERN_ACP -and (Get-Command $env:TERN_ACP')) {
			return $null
		}
	}

	$invoke = "& `$env:TERN_ACP acp '--typed=$cli'"
	if ($argTexts.Count -gt 0) {
		$invoke += ' ' + ($argTexts -join ' ')
	}
	$parts = @()
	foreach ($e in $topEnvs) { $parts += $e.Text }
	if ($fnEnvs.Count -gt 0) {
		$names = @($fnEnvs | ForEach-Object { $_.Name } | Select-Object -Unique)
		$save = @()
		$restore = @()
		$k = 0
		foreach ($n in $names) {
			$envLit = "'Env:" + $n.Replace("'", "''") + "'"
			$save += "`$__ka_h$k = Test-Path -LiteralPath $envLit; `$__ka_v$k = if (`$__ka_h$k) { (Get-Item -LiteralPath $envLit).Value } else { `$null }"
			$restore += "if (`$__ka_h$k) { Set-Item -LiteralPath $envLit -Value `$__ka_v$k } else { Remove-Item -LiteralPath $envLit -ErrorAction Ignore }"
			$k++
		}
		$apply = @($fnEnvs | ForEach-Object { $_.Text })
		$parts += ($save -join '; ')
		$parts += 'try { ' + (($apply + @($invoke)) -join '; ') + ' } finally { ' + ($restore -join '; ') + ' }'
	} else {
		$parts += $invoke
	}
	$parts -join '; '
}

# Runs the resolved ACP command stashed by `PSConsoleHostReadLine` as a normal
# top-level command (outside PSReadLine's key handler).
function global:__ksi_acp_run {
	Set-StrictMode -Off
	$cmd = $global:__ksi.acpCmd
	$global:__ksi.acpCmd = $null
	if ($cmd) {
		& ([scriptblock]::Create($cmd))
	}
}
