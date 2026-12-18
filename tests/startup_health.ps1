#requires -Version 5.1
param([string]$StartupScript = (Join-Path $PSScriptRoot '../scripts/start.ps1'))
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tokens = $null
$parseErrors = $null
$syntax = [System.Management.Automation.Language.Parser]::ParseFile((Resolve-Path -LiteralPath $StartupScript), [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count -ne 0) { throw 'Startup script has syntax errors' }
$definitions = $syntax.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Get-GatewayReadinessError' }, $true)
if ($definitions.Count -ne 1) { throw 'Expected the startup readiness function' }
. ([scriptblock]::Create($definitions[0].Extent.Text))
foreach ($mask in 0..7) {
    $shell = [bool]($mask -band 1)
    $delegate = [bool]($mask -band 2)
    $image = [bool]($mask -band 4)
    $names = @('workspace_snapshot', 'code_outline', 'code_search', 'code_context', 'batch_read', 'safe_patch', 'git_diff', 'scoped_exec', 'rollback_last')
    if ($shell) { $names += 'shell_exec' }
    if ($delegate) { $names += @('get_pending_task', 'report_task_done', 'batch_submit', 'batch_status', 'batch_wait', 'batch_cancel', 'batch_list', 'workspace_switch', 'batch_concurrency_advice') }
    if ($image) { $names += 'read_image' }
    $health = [pscustomobject]@{ status = 'ok'; shell_exec = $shell; delegate = $delegate; web_lead = $delegate; read_image = $image; tools = $names.Count; tool_names = $names }
    $errorReason = Get-GatewayReadinessError $health $shell $delegate $delegate
    if ($errorReason) { throw "Rejected mask ${mask}: $errorReason" }
    $health.tool_names = $names + 'new_optional_tool'
    $health.tools++
    if (Get-GatewayReadinessError $health $shell $delegate $delegate) { throw 'Optional new tool blocks readiness' }
    $health.tool_names = @($names | Where-Object { $_ -cne 'workspace_snapshot' })
    if ((Get-GatewayReadinessError $health $shell $delegate $delegate) -notlike '*workspace_snapshot*') { throw 'Expected missing tool to be named' }
    $health.tool_names = $names
    if ((Get-GatewayReadinessError $health (!$shell) $delegate $delegate) -notlike '*shell_exec*') { throw 'Expected mismatched capability to be named' }
}
Write-Output 'Startup readiness passed eight feature combinations and negative cases'
