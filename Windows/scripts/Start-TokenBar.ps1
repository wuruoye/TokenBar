#requires -Version 5.1
[CmdletBinding()]
param([switch]$Background)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$projectRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $projectRoot '..'))
$builtApp = [IO.Path]::GetFullPath((Join-Path $projectRoot 'src-tauri/target/release/tokenbar-windows.exe'))
if (-not (Test-Path -LiteralPath $builtApp -PathType Leaf)) {
    throw 'Build TokenBar first with Windows/scripts/Build-TokenBar.ps1.'
}
$builtHelper = @(
    (Join-Path $repositoryRoot 'Helper/target/release/tokenbar-helper.exe'),
    (Join-Path $projectRoot 'src-tauri/target/release/tokenbar-helper.exe'),
    (Join-Path $projectRoot 'src-tauri/binaries/tokenbar-helper-x86_64-pc-windows-msvc.exe')
) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
    Sort-Object { (Get-Item -LiteralPath $_).LastWriteTimeUtc } -Descending |
    Select-Object -First 1

# Stop any running TokenBar instances to release file locks and prevent single-instance collisions.
foreach ($procName in @('tokenbar-windows', 'tokenbar-helper')) {
    foreach ($proc in @(Get-Process -Name $procName -ErrorAction SilentlyContinue)) {
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
        try { $proc.WaitForExit(5000) | Out-Null } catch {}
    }
}

$installRoot = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Programs\TokenBar' } else { $null }
if ($installRoot -and (Test-Path -LiteralPath $installRoot -PathType Container)) {
    Copy-Item -LiteralPath $builtApp -Destination (Join-Path $installRoot 'tokenbar-windows.exe') -Force
    if ($builtHelper) {
        Copy-Item -LiteralPath $builtHelper -Destination (Join-Path $installRoot 'tokenbar-helper.exe') -Force
    }
    $licensesHtml = Join-Path $projectRoot 'ThirdPartyLicenses.html'
    if (Test-Path -LiteralPath $licensesHtml -PathType Leaf) {
        Copy-Item -LiteralPath $licensesHtml -Destination (Join-Path $installRoot 'ThirdPartyLicenses.html') -Force
    }
    $licenseTxt = Join-Path $repositoryRoot 'LICENSE'
    if (Test-Path -LiteralPath $licenseTxt -PathType Leaf) {
        Copy-Item -LiteralPath $licenseTxt -Destination (Join-Path $installRoot 'LICENSE.txt') -Force
    }
    $application = Join-Path $installRoot 'tokenbar-windows.exe'
} else {
    $application = $builtApp
}

$workDir = Split-Path -Parent $application
$taskName = 'TokenBarLaunchInteractive'
try {
    $actionParams = @{ Execute = $application; WorkingDirectory = $workDir }
    if ($Background) { $actionParams.Argument = '--background' }
    $action = New-ScheduledTaskAction @actionParams
    $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
    Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings -Force | Out-Null
    Start-ScheduledTask -TaskName $taskName
} catch {
    if ($Background) {
        Start-Process -FilePath $application -ArgumentList '--background' -WorkingDirectory $workDir
    } else {
        Start-Process -FilePath $application -WorkingDirectory $workDir
    }
}
