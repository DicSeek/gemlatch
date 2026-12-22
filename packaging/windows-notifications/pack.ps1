#Requires -Version 7.0
param(
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Output,
    [Parameter(Mandatory)][string]$Publisher,
    [Parameter(Mandatory)][version]$Version,
    [ValidateSet('x64', 'arm64')][string]$Architecture = 'x64',
    [string]$CertificateThumbprint,
    [string]$SdkTools
)

$ErrorActionPreference = 'Stop'
$Binary = (Resolve-Path -LiteralPath $Binary).Path
$Output = [IO.Path]::GetFullPath($Output)
if (Test-Path -LiteralPath $Output) { throw 'Choose a new output file.' }
if ([IO.Path]::GetExtension($Output) -ne '.msix' -or $Version.Revision -lt 0) {
    throw 'Supply an .msix output path and a four-part MSIX version.'
}
if (!$SdkTools) {
    $bin = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits/10/bin'
    $SdkTools = Get-ChildItem -LiteralPath $bin -Directory |
        Where-Object { $_.Name -match '^10\.\d+\.\d+\.\d+$' } |
        Sort-Object { [version]$_.Name } -Descending |
        ForEach-Object { Join-Path $_.FullName 'x64' } |
        Where-Object { Test-Path -LiteralPath (Join-Path $_ 'makeappx.exe') } |
        Select-Object -First 1
    if (!$SdkTools) { throw 'The Windows SDK MakeAppx tool is required.' }
}

Add-Type -AssemblyName System.Drawing.Common
$staging = [IO.Directory]::CreateTempSubdirectory('gemlatch-notifications-')
try {
    $assets = $staging.CreateSubdirectory('Assets')
    $manifest = [xml](Get-Content -LiteralPath (Join-Path $PSScriptRoot 'AppxManifest.xml') -Raw)
    $manifest.Package.Identity.Publisher = $Publisher
    $manifest.Package.Identity.Version = $Version.ToString()
    $manifest.Package.Identity.ProcessorArchitecture = $Architecture
    $manifest.Save((Join-Path $staging.FullName 'AppxManifest.xml'))
    Copy-Item -LiteralPath $Binary -Destination (Join-Path $staging.FullName 'gemlatch.exe')

    foreach ($asset in @{ 'StoreLogo.png' = 50; 'Square150x150Logo.png' = 150; 'Square44x44Logo.png' = 44 }.GetEnumerator()) {
        $size = $asset.Value
        $bitmap = [Drawing.Bitmap]::new($size, $size)
        $drawing = [Drawing.Graphics]::FromImage($bitmap)
        try {
            $drawing.Clear([Drawing.Color]::FromArgb(28, 38, 70))
            $drawing.SmoothingMode = [Drawing.Drawing2D.SmoothingMode]::AntiAlias
            $half = [single]($size / 2)
            $near = [single]($size / 5)
            $far = [single]($size - $near)
            [Drawing.PointF[]]$corners = @(
                [Drawing.PointF]::new($half, $near)
                [Drawing.PointF]::new($far, $half)
                [Drawing.PointF]::new($half, $far)
                [Drawing.PointF]::new($near, $half)
            )
            $drawing.FillPolygon([Drawing.Brushes]::CornflowerBlue, $corners)
            $bitmap.Save((Join-Path $assets.FullName $asset.Key), [Drawing.Imaging.ImageFormat]::Png)
        } finally {
            $drawing.Dispose()
            $bitmap.Dispose()
        }
    }

    & (Join-Path $SdkTools 'makeappx.exe') pack /d $staging.FullName /p $Output /no
    if ($LASTEXITCODE) { throw "MakeAppx exited $LASTEXITCODE." }
    if ($CertificateThumbprint) {
        & (Join-Path $SdkTools 'signtool.exe') sign /fd SHA256 /sha1 $CertificateThumbprint $Output
        if ($LASTEXITCODE) { throw "SignTool exited $LASTEXITCODE." }
    }
    Get-Item -LiteralPath $Output
} finally {
    foreach ($name in @('StoreLogo.png', 'Square150x150Logo.png', 'Square44x44Logo.png')) {
        [IO.File]::Delete((Join-Path $staging.FullName "Assets/$name"))
    }
    [IO.File]::Delete((Join-Path $staging.FullName 'AppxManifest.xml'))
    [IO.File]::Delete((Join-Path $staging.FullName 'gemlatch.exe'))
    if ([IO.Directory]::Exists((Join-Path $staging.FullName 'Assets'))) {
        [IO.Directory]::Delete((Join-Path $staging.FullName 'Assets'))
    }
    [IO.Directory]::Delete($staging.FullName)
}
