#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$Workspace = '',
    [int]$Port = 3006,
    [switch]$RequireCleanWorkspace
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
$OutputEncoding = [Console]::OutputEncoding

$repoRoot = Split-Path -Parent $PSScriptRoot
$runtimeDir = Join-Path $repoRoot '.runtime'
$Exe = Join-Path $repoRoot 'target\release\gemlatch.exe'
$UrlFile = Join-Path $runtimeDir 'current-mcp-url.txt'
$LastWorkspaceFile = Join-Path $runtimeDir 'last-workspace.txt'
$Results = New-Object System.Collections.Generic.List[object]
$script:RequestId = 10
$script:Endpoint = $null
$script:Origin = $null
$script:Key = $null
$script:McpHeaders = @{ Accept = 'application/json, text/event-stream'; 'MCP-Protocol-Version' = '2025-11-25' }
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Add-Result {
    param([int]$Id, [string]$Name, [bool]$Passed, [string]$Detail)
    if ($script:Endpoint) { $Detail = $Detail.Replace($script:Endpoint, '<private MCP URL>') }
    if ($script:Key) { $Detail = $Detail.Replace($script:Key, '<redacted>') }
    $Results.Add([pscustomobject]@{
        ID = ('{0:D2}' -f $Id)
        Status = $(if ($Passed) { 'PASS' } else { 'FAIL' })
        Check = $Name
        Detail = ($Detail -replace '[\r\n]+', ' ')
    })
}

function Run-Case {
    param([int]$Id, [string]$Name, [scriptblock]$Action)
    try {
        $result = & $Action
        if ($null -eq $result -or $null -eq $result.PSObject.Properties['Passed']) {
            throw 'Test did not return a Passed result.'
        }
        Add-Result $Id $Name ([bool]$result.Passed) ([string]$result.Detail)
    } catch {
        Add-Result $Id $Name $false $_.Exception.Message
    }
}

function Invoke-Http {
    param(
        [Parameter(Mandatory = $true)][string]$Uri,
        [string]$Method = 'GET',
        [string]$Body = '',
        [hashtable]$Headers = @{},
        [int]$TimeoutSec = 20
    )
    $parameters = @{
        Uri = $Uri; Method = $Method; TimeoutSec = $TimeoutSec; UseBasicParsing = $true; Proxy = $null
    }
    if ($Method -in @('POST', 'PUT', 'PATCH')) {
        $parameters.ContentType = 'application/json'
        $parameters.Body = $Body
    }
    if ($Headers.Count -gt 0) { $parameters.Headers = $Headers }
    try {
        $response = Invoke-WebRequest @parameters
        return [pscustomobject]@{ Status = [int]$response.StatusCode; Content = [string]$response.Content; Error = '' }
    } catch {
        $status = 0
        $content = ''
        try {
            if ($null -ne $_.Exception.Response) {
                $status = [int]$_.Exception.Response.StatusCode
                $stream = $_.Exception.Response.GetResponseStream()
                if ($null -ne $stream) {
                    $reader = New-Object IO.StreamReader($stream)
                    try { $content = $reader.ReadToEnd() } finally { $reader.Dispose() }
                }
            }
        } catch { }
        return [pscustomobject]@{ Status = $status; Content = $content; Error = $_.Exception.Message }
    }
}

function Convert-McpJson {
    param([Parameter(Mandatory = $true)][string]$Content)
    $trimmed = $Content.Trim()
    if ($trimmed.StartsWith('data:')) {
        $match = [regex]::Match($trimmed, '(?ms)^data:\s*(\{.*?\})\s*$')
        if (-not $match.Success) { throw 'MCP response was not valid JSON or a single JSON SSE event.' }
        $trimmed = $match.Groups[1].Value
    }
    return ($trimmed | ConvertFrom-Json)
}

function Invoke-Mcp {
    param([Parameter(Mandatory = $true)]$Payload)
    $body = $Payload | ConvertTo-Json -Depth 24 -Compress
    $response = Invoke-Http -Uri $script:Endpoint -Method POST -Headers $script:McpHeaders -Body $body -TimeoutSec 35
    $json = $null
    if ($response.Content) {
        try { $json = Convert-McpJson $response.Content } catch {
            if ($response.Status -eq 200) { throw "MCP response parsing failed: $($_.Exception.Message)" }
        }
    }
    return [pscustomobject]@{ Status = $response.Status; Json = $json; Content = $response.Content; Error = $response.Error }
}

function Invoke-Tool {
    param([Parameter(Mandatory = $true)][string]$Name, [Parameter(Mandatory = $true)]$Arguments)
    $script:RequestId++
    $reply = Invoke-Mcp @{ jsonrpc = '2.0'; id = $script:RequestId; method = 'tools/call'; params = @{ name = $Name; arguments = $Arguments } }
    if ($reply.Status -ne 200) { throw "tools/call $Name returned HTTP $($reply.Status): $($reply.Error) $($reply.Content)" }
    if ($null -eq $reply.Json -or $null -eq $reply.Json.result) {
        if ($reply.Json.error) { throw "tools/call $Name JSON-RPC error: $($reply.Json.error.message)" }
        throw "tools/call $Name returned no result."
    }
    $text = (@($reply.Json.result.content | ForEach-Object { $_.text }) -join "`n")
    return [pscustomobject]@{ IsError = [bool]$reply.Json.result.isError; Text = $text; Json = $reply.Json }
}

function Get-GitStatus {
    param([string]$Path)
    $output = @(& git -C $Path status --short 2>&1)
    $code = $LASTEXITCODE
    return [pscustomobject]@{ ExitCode = $code; Lines = @($output | ForEach-Object { [string]$_ }) }
}

# Resolve workspace from -Workspace, running gateway process --root, or last-workspace.txt.
$WorkspaceRoot = $Workspace
if ([string]::IsNullOrWhiteSpace($WorkspaceRoot)) {
    try {
        $listener = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction Stop | Select-Object -First 1
        $processInfo = Get-CimInstance Win32_Process -Filter "ProcessId = $($listener.OwningProcess)" -ErrorAction Stop
        $rootMatch = [regex]::Match([string]$processInfo.CommandLine, '--root\s+(?:"([^"]+)"|(\S+))')
        if ($rootMatch.Success) {
            $WorkspaceRoot = if ($rootMatch.Groups[1].Success) { $rootMatch.Groups[1].Value } else { $rootMatch.Groups[2].Value }
        }
    } catch { }
}
if ([string]::IsNullOrWhiteSpace($WorkspaceRoot) -and (Test-Path -LiteralPath $LastWorkspaceFile -PathType Leaf)) {
    $WorkspaceRoot = [IO.File]::ReadAllText($LastWorkspaceFile).Trim()
}
if ([string]::IsNullOrWhiteSpace($WorkspaceRoot)) {
    throw 'Could not determine workspace root. Pass -Workspace <path> or start the gateway first.'
}

if (Test-Path -LiteralPath $UrlFile -PathType Leaf) {
    $script:Endpoint = [IO.File]::ReadAllText($UrlFile).Trim()
}
$urlMatch = [regex]::Match([string]$script:Endpoint, '^(https://[^/]+)/mcp/([A-Za-z0-9_-]{43})$')
if ($urlMatch.Success) {
    $script:Origin = $urlMatch.Groups[1].Value
    $script:Key = $urlMatch.Groups[2].Value
} else {
    $script:Endpoint = $null
}

Run-Case 1 'Loopback-only listener' {
    $listeners = @(Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue)
    $addresses = @($listeners | ForEach-Object { [string]$_.LocalAddress } | Sort-Object -Unique)
    $ok = ($listeners.Count -eq 1 -and $addresses.Count -eq 1 -and $addresses[0] -eq '127.0.0.1')
    [pscustomobject]@{ Passed = $ok; Detail = "listeners=$($listeners.Count); addresses=$($addresses -join ',')" }
}

Run-Case 2 'Local health endpoint' {
    $response = Invoke-Http -Uri "http://127.0.0.1:$Port/health"
    $json = $null
    if ($response.Content) { try { $json = $response.Content | ConvertFrom-Json } catch { } }
    $tools = if ($null -ne $json -and $null -ne $json.PSObject.Properties['tools']) { [int]$json.tools } else { -1 }
    $script:ExpectedTools = $tools
    $script:ExpectedShell = [bool]$json.shell_exec
    $script:ExpectedDelegate = [bool]$json.delegate
    $script:ExpectedReadImage = $null -ne $json.PSObject.Properties['read_image'] -and [bool]$json.read_image
    $calcTools = 8 + [int]$script:ExpectedShell + (6 * [int]$script:ExpectedDelegate) + [int]$script:ExpectedReadImage
    $modeOk = ($tools -eq $calcTools)
    $ok = ($response.Status -eq 200 -and $null -ne $json -and $modeOk)
    [pscustomobject]@{ Passed = $ok; Detail = "HTTP $($response.Status); tools=$tools; shell_exec=$($json.shell_exec); delegate=$($json.delegate); read_image=$script:ExpectedReadImage" }
}

Run-Case 3 'Tunnel header isolation' {
    if (-not $script:Origin) { throw "$UrlFile does not contain a valid private HTTPS MCP URL." }
    $health = Invoke-Http -Uri "$($script:Origin)/health"
    $abort = Invoke-Http -Uri "$($script:Origin)/abort" -Method POST -Body '{}'
    $ok = ($health.Status -eq 403 -and $abort.Status -eq 403)
    [pscustomobject]@{ Passed = $ok; Detail = "public GET /health=$($health.Status), POST /abort=$($abort.Status) (expected 403/403)" }
}

Run-Case 4 'Wrong key rejection' {
    if (-not $script:Origin) { throw "$UrlFile does not contain a valid private HTTPS MCP URL." }
    $response = Invoke-Http -Uri "$($script:Origin)/mcp/invalid-key-test" -Method POST -Body '{}'
    [pscustomobject]@{ Passed = ($response.Status -eq 404); Detail = "public invalid key HTTP $($response.Status) (expected 404)" }
}

Run-Case 5 'HTTPS initialize & instructions' {
    if (-not $script:Endpoint) { throw "$UrlFile does not contain a valid private HTTPS MCP URL." }
    $payload = @{
        jsonrpc = '2.0'; id = 1; method = 'initialize'
        params = @{ protocolVersion = '2025-11-25'; capabilities = @{}; clientInfo = @{ name = 'gemlatch-e2e'; version = '1.0' } }
    }
    $reply = Invoke-Mcp $payload
    $instructions = if ($null -ne $reply.Json) { [string]$reply.Json.result.instructions } else { '' }
    $ok = ($reply.Status -eq 200 -and -not [string]::IsNullOrWhiteSpace($instructions))
    [pscustomobject]@{ Passed = $ok; Detail = "HTTPS initialize=$($reply.Status); instructions=$($instructions.Length) chars" }
}

Run-Case 6 'tools & safety annotations (mode-aware)' {
    $reply = Invoke-Mcp @{ jsonrpc = '2.0'; id = 2; method = 'tools/list' }
    if ($reply.Status -ne 200 -or $null -eq $reply.Json.result) { throw "tools/list HTTP $($reply.Status)" }
    $tools = @($reply.Json.result.tools)
    $expected = if ($null -ne $script:ExpectedTools -and $script:ExpectedTools -in (8..12)) { $script:ExpectedTools } else { 9 }
    $readOnlyNames = @('workspace_snapshot', 'code_outline', 'code_search', 'batch_read', 'git_diff', 'get_pending_task', 'read_image')
    $nonDestructiveWrite = @('report_task_done')
    $ok = ($tools.Count -eq $expected)
    foreach ($tool in $tools) {
        if ($tool.name -in $readOnlyNames) {
            $ok = $ok -and ($tool.annotations.readOnlyHint -eq $true) -and ($tool.annotations.destructiveHint -eq $false)
        } elseif ($tool.name -in $nonDestructiveWrite) {
            $ok = $ok -and ($tool.annotations.readOnlyHint -eq $false) -and ($tool.annotations.destructiveHint -eq $false)
        } else {
            $ok = $ok -and ($tool.annotations.destructiveHint -eq $true)
        }
    }
    $hasShell = (@($tools.name) -contains 'shell_exec')
    $hasDelegate = (@($tools.name) -contains 'get_pending_task') -and (@($tools.name) -contains 'report_task_done')
    $hasReadImage = @($tools.name) -contains 'read_image'
    $ok = $ok -and ($hasShell -eq [bool]$script:ExpectedShell)
    $ok = $ok -and ($hasDelegate -eq [bool]$script:ExpectedDelegate)
    $ok = $ok -and ($hasReadImage -eq [bool]$script:ExpectedReadImage)
    $ok = $ok -and (@($tools.name | Sort-Object -Unique).Count -eq $expected)
    [pscustomobject]@{ Passed = $ok; Detail = "HTTP 200; expected=$expected; count=$($tools.Count); shell_exec=$hasShell; names=$(($tools | ForEach-Object { $_.name }) -join ',')" }
}

Run-Case 7 'Empty --root fails closed' {
    if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { throw "Release executable not found: $Exe" }
    $probeDir = Join-Path $env:TEMP ('mcp-e2e-empty-root-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $probeDir | Out-Null
    $keyPath = Join-Path $probeDir 'probe.key'
    $probe = $null
    try {
        $startInfo = New-Object System.Diagnostics.ProcessStartInfo
        $startInfo.FileName = $Exe
        $startInfo.Arguments = '--root "" --host 127.0.0.1 --port 0 --key-file "{0}"' -f $keyPath
        $startInfo.WorkingDirectory = Split-Path -Parent $Exe
        $startInfo.UseShellExecute = $false
        $startInfo.CreateNoWindow = $true
        $startInfo.RedirectStandardOutput = $true
        $startInfo.RedirectStandardError = $true
        $probe = New-Object System.Diagnostics.Process
        $probe.StartInfo = $startInfo
        [void]$probe.Start()
        $stdoutTask = $probe.StandardOutput.ReadToEndAsync()
        $stderrTask = $probe.StandardError.ReadToEndAsync()
        if (-not $probe.WaitForExit(7000)) {
            $probe.Kill()
            [void]$probe.WaitForExit(3000)
            throw 'Probe did not exit; it was terminated by this verifier.'
        }
        $exitCode = $probe.ExitCode
        $errorText = $stderrTask.GetAwaiter().GetResult()
        [void]$stdoutTask.GetAwaiter().GetResult()
        $ok = ($null -ne $exitCode -and $exitCode -ne 0 -and $errorText.Contains('--root must be a non-empty existing directory'))
        [pscustomobject]@{ Passed = $ok; Detail = "exit=$exitCode; explicit empty-root diagnostic=$($errorText.Contains('--root must be a non-empty existing directory'))" }
    } finally {
        if ($null -ne $probe) {
            if (-not $probe.HasExited) { $probe.Kill(); [void]$probe.WaitForExit(3000) }
            $probe.Dispose()
        }
        Remove-Item -LiteralPath $probeDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Run-Case 8 'Path traversal & outside-root block' {
    $traversal = Invoke-Tool -Name 'batch_read' -Arguments @{ items = @(@{ path = '../Cargo.toml'; start_line = 1; end_line = 2 }) }
    $absolute = Invoke-Tool -Name 'batch_read' -Arguments @{ items = @(@{ path = 'C:/Windows/win.ini'; start_line = 1; end_line = 2 }) }
    $ok = ($traversal.IsError -and $traversal.Text -match '(?i)error|traversal|outside|reserved' -and
           $absolute.IsError -and $absolute.Text -match '(?i)error|outside|reserved')
    [pscustomobject]@{ Passed = $ok; Detail = "../ rejected=$($traversal.IsError); absolute path rejected=$($absolute.IsError)" }
}

Run-Case 9 'Tree, gitignore & workspace ledger' {
    $result = Invoke-Tool -Name 'workspace_snapshot' -Arguments @{ depth = 5; max_entries = 500 }
    $hasTree = $result.Text.Contains('[WORKSPACE TREE]')
    $hasLedger = $result.Text.Contains('[WORKSPACE LEDGER]')
    $treeSection = ($result.Text -split '\[git status --short\]|\[WORKSPACE LEDGER\]', 2)[0]
    $hasTarget = $treeSection -match '(?im)^\s*target/'
    $targetExists = Test-Path -LiteralPath (Join-Path $WorkspaceRoot 'target') -PathType Container
    $ignored = @(& git -C $WorkspaceRoot ls-files --others --ignored --exclude-standard --directory 2>$null)
    $ignoreOk = $true
    if ($LASTEXITCODE -eq 0) {
        $candidate = $ignored | Where-Object {
            $_ -match '/$' -and $_ -notmatch '(^|/)(target|node_modules|\.git|\.mcp-trash)(/|$)' -and
            (Test-Path -LiteralPath (Join-Path $WorkspaceRoot $_) -PathType Container)
        } | Select-Object -First 1
        if ($candidate) {
            $relative = ([string]$candidate).TrimEnd('/')
            $parent = Split-Path -Path $relative -Parent
            if (-not $parent) { $parent = '.' }
            $name = Split-Path -Path $relative -Leaf
            $parentTree = Invoke-Tool -Name 'workspace_snapshot' -Arguments @{ subpath = $parent; depth = 1; max_entries = 500 }
            $section = ($parentTree.Text -split '\[git status --short\]|\[WORKSPACE LEDGER\]', 2)[0]
            $ignoreOk = (-not $parentTree.IsError -and $section -notmatch '\[entries folded;' -and
                $section -notmatch ('(?m)^\s*' + [regex]::Escape($name) + '/'))
        }
    }
    $ok = (-not $result.IsError -and $hasTree -and $hasLedger -and (-not $targetExists -or -not $hasTarget) -and $ignoreOk)
    [pscustomobject]@{ Passed = $ok; Detail = "tree=$hasTree; ledger=$hasLedger; targetExcluded=$(-not $targetExists -or -not $hasTarget); gitignoreOk=$ignoreOk" }
}

Run-Case 10 'AST code_outline signatures' {
    $result = Invoke-Tool -Name 'code_outline' -Arguments @{ max_files = 40 }
    $hasStruct = $result.Text -match '(?m)^[^\r\n]+\.rs:.*\bL\d+ (?:pub(?:\s*\([^)]*\))?\s+)?struct\s+\w+'
    $hasFunction = $result.Text -match '(?m)^[^\r\n]+\.rs:.*\bL\d+ [^|\r\n]*\bfn\s+\w+'
    $ok = (-not $result.IsError -and ($hasStruct -or $hasFunction))
    [pscustomobject]@{ Passed = $ok; Detail = "isError=$($result.IsError); struct+line=$hasStruct; fn+line=$hasFunction" }
}

Run-Case 11 'code_search & batch_read' {
    $search = Invoke-Tool -Name 'code_search' -Arguments @{ pattern = 'fn '; glob = '*.rs'; max_hits = 10; context = 0 }
    $read = Invoke-Tool -Name 'batch_read' -Arguments @{ items = @(@{ path = 'Cargo.toml'; start_line = 1; end_line = 20 }) }
    $cargoLines = [IO.File]::ReadAllLines((Join-Path $WorkspaceRoot 'Cargo.toml'))
    $lineCount = [Math]::Min(20, $cargoLines.Length)
    $hasLines = ($lineCount -gt 0 -and $read.Text -notmatch '(?m)^L21:')
    for ($i = 0; $i -lt $lineCount; $i++) {
        $expected = 'L{0}: {1}' -f ($i + 1), $cargoLines[$i]
        $hasLines = $hasLines -and ($read.Text -cmatch ('(?m)^' + [regex]::Escape($expected) + '\r?$'))
    }
    $searchHit = $search.Text -match '(?m)^.+\.rs:\d+:.*\bfn\s+'
    $ok = (-not $search.IsError -and $searchHit -and -not $read.IsError -and $hasLines)
    [pscustomobject]@{ Passed = $ok; Detail = "code_search hit=$searchHit; Cargo.toml L1-L$lineCount matches local=$hasLines" }
}

Run-Case 12 'safe_patch, verify-on-write, rollback & baseline' {
    if (-not (Test-Path -LiteralPath $WorkspaceRoot -PathType Container)) { throw "Workspace root not found: $WorkspaceRoot" }
    $tempName = 'mcp_e2e_probe.txt'
    $tempPath = Join-Path $WorkspaceRoot $tempName
    if (Test-Path -LiteralPath $tempPath) { throw "Refusing to overwrite pre-existing $tempName." }
    $original = "DUP`nDUP`nUNIQUE`n"
    $preStatus = Get-GitStatus $WorkspaceRoot
    if ($preStatus.ExitCode -ne 0) { throw "git status --short failed before test: $($preStatus.Lines -join '; ')" }
    $duplicateOk = $false
    $verifyOk = $false
    $rollbackOk = $false
    $cleanupOk = $false
    $patchSnapshot = $null
    [IO.File]::WriteAllText($tempPath, $original, $Utf8NoBom)
    try {
        $duplicate = Invoke-Tool -Name 'safe_patch' -Arguments @{ edits = @(@{ path = $tempName; old_str = 'DUP'; new_str = 'REPLACED'; expect = 1 }) }
        $fileStillOriginal = ([IO.File]::ReadAllText($tempPath) -ceq $original)
        $duplicateOk = ($duplicate.IsError -and $duplicate.Text -match 'expected 1 matches, actual 2' -and $fileStillOriginal)

        $verifiedPatch = Invoke-Tool -Name 'safe_patch' -Arguments @{
            edits = @(@{ path = $tempName; old_str = 'UNIQUE'; new_str = 'PATCHED'; expect = 1 })
            verify = 'git_readonly'
        }
        $verifyDiff = ($verifiedPatch.Text -match ('(?m)^--- a/' + [regex]::Escape($tempName)) -or $verifiedPatch.Text -match '(?m)^@@')
        $verifySnapshotMatch = [regex]::Match($verifiedPatch.Text, '(?m)^\[SNAPSHOT\]\s+([^\r\n]+)')
        $verifyOk = (-not $verifiedPatch.IsError -and $verifyDiff -and $verifySnapshotMatch.Success -and
                     $verifiedPatch.Text.Contains('[VERIFY RESULT]') -and $verifiedPatch.Text -match '(?i)status:\s*Pass')
        if ($verifySnapshotMatch.Success) { $patchSnapshot = $verifySnapshotMatch.Groups[1].Value.Trim() }

        if ($patchSnapshot) {
            $rollback = Invoke-Tool -Name 'rollback_last' -Arguments @{ snapshot_id = $patchSnapshot }
            $rollbackOk = (-not $rollback.IsError -and $rollback.Text.Contains('[RESTORED]') -and
                           ([IO.File]::ReadAllText($tempPath) -ceq $original))
        }
    } finally {
        if (Test-Path -LiteralPath $tempPath -PathType Leaf) {
            $contents = [IO.File]::ReadAllText($tempPath)
            if ($contents -cne $original -and $patchSnapshot) {
                try {
                    $null = Invoke-Tool -Name 'rollback_last' -Arguments @{ snapshot_id = $patchSnapshot }
                    $contents = [IO.File]::ReadAllText($tempPath)
                } catch { }
            }
            if ($contents -ceq $original) {
                Remove-Item -LiteralPath $tempPath -Force
                $cleanupOk = -not (Test-Path -LiteralPath $tempPath)
            }
        }
    }
    $postStatus = Get-GitStatus $WorkspaceRoot
    $sameStatus = (($preStatus.Lines -join "`n") -ceq ($postStatus.Lines -join "`n"))
    $zeroStatus = ($postStatus.ExitCode -eq 0 -and $postStatus.Lines.Count -eq 0)
    $gitOk = if ($RequireCleanWorkspace) { $zeroStatus } else { $sameStatus }
    $passed = ($duplicateOk -and $verifyOk -and $rollbackOk -and $cleanupOk -and $gitOk)
    $details = "duplicate-rejection=$duplicateOk; verify-on-write=$verifyOk; rollback=$rollbackOk; temp-removed=$cleanupOk; baseline-preserved=$sameStatus; status-zero=$zeroStatus"
    if ($preStatus.Lines.Count -gt 0) { $details += "; pre-existing dirty entries=$($preStatus.Lines.Count)" }
    [pscustomobject]@{ Passed = $passed; Detail = $details }
}

Run-Case 13 'Allowlist command & shell rejection' {
    $valid = Invoke-Tool -Name 'scoped_exec' -Arguments @{ preset = 'git_readonly'; args = @('status', '--short') }
    $badPreset = Invoke-Tool -Name 'scoped_exec' -Arguments @{ preset = 'not-a-preset'; args = @() }
    $badArg = Invoke-Tool -Name 'scoped_exec' -Arguments @{ preset = 'git_readonly'; args = @('status', '& whoami') }
    $validOk = (-not $valid.IsError -and $valid.Text -match '(?i)status:\s*Pass' -and $valid.Text -match 'exit_code:\s*Some\(0\)')
    $rejectOk = ($badPreset.IsError -and $badArg.IsError)
    [pscustomobject]@{ Passed = ($validOk -and $rejectOk); Detail = "git status accepted=$validOk; illegal preset rejected=$($badPreset.IsError); shell metacharacter rejected=$($badArg.IsError)" }
}

Run-Case 14 'Local /abort endpoint' {
    $abort = Invoke-Http -Uri "http://127.0.0.1:$Port/abort" -Method POST -Body '{}'
    Start-Sleep -Milliseconds 150
    $health = Invoke-Http -Uri "http://127.0.0.1:$Port/health"
    [pscustomobject]@{ Passed = ($abort.Status -eq 200 -and $health.Status -eq 200); Detail = "POST /abort=$($abort.Status); subsequent /health=$($health.Status)" }
}

Write-Host ''
Write-Host 'gemlatch — 14-item end-to-end acceptance' -ForegroundColor Cyan
$Results | Format-Table -Property ID, Status, Check, Detail -AutoSize -Wrap | Out-Host
$failed = @($Results | Where-Object { $_.Status -ne 'PASS' })
if ($failed.Count -eq 0) {
    Write-Host ''
    Write-Host 'ALL 14 CHECKS PASSED.' -ForegroundColor Green
    Write-Host "Private HTTPS MCP URL saved in: $UrlFile" -ForegroundColor Yellow
    exit 0
}
Write-Host "`n$($failed.Count) of 14 checks failed." -ForegroundColor Red
exit 1
