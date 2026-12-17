#requires -Version 5.1
param([string]$StartupScript = (Join-Path $PSScriptRoot '../scripts/start.ps1'))
$ErrorActionPreference = 'Stop'
$tokens = $null
$parseErrors = $null
$syntax = [System.Management.Automation.Language.Parser]::ParseFile((Resolve-Path -LiteralPath $StartupScript), [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count -ne 0) { throw 'Startup script has syntax errors' }
$assignment = $syntax.FindAll({ param($node) $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and $node.Left.Extent.Text -eq '$expectedTools' }, $true)
if ($assignment.Count -ne 1) { throw 'Expected one startup health tool-count calculation' }
$calculation = [scriptblock]::Create($assignment[0].Extent.Text)
foreach ($shell in @($false, $true)) {
    foreach ($delegate in @($false, $true)) {
        foreach ($image in @($false, $true)) {
            $health = [pscustomobject]@{ shell_exec = $shell; delegate = $delegate; read_image = $image }
            $readImage = $image
            . $calculation
            $actualTools = @('workspace_snapshot', 'code_outline', 'code_search', 'code_context', 'batch_read', 'safe_patch', 'git_diff', 'scoped_exec', 'rollback_last')
            if ($shell) { $actualTools += 'shell_exec' }
            if ($delegate) { $actualTools += @('get_pending_task', 'report_task_done', 'batch_submit', 'batch_status', 'batch_wait', 'batch_cancel', 'batch_list', 'workspace_switch') }
            if ($image) { $actualTools += 'read_image' }
            if ($expectedTools -ne $actualTools.Count) { throw "Health readiness rejects tools=$($actualTools.Count), delegate=$delegate, shell=$shell, image=$image" }
        }
    }
}
Write-Output 'Startup health tool counts passed for all feature combinations'
