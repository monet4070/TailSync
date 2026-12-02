[CmdletBinding()]
param([string]$Target = 'x86_64-pc-windows-msvc')
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$Repository = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$HelperTarget = Join-Path $Repository 'target-clipboard-helper'
$BuildArguments = @('build', '--locked', '--release', '--manifest-path', (Join-Path $Repository 'tools/clipboard-helper/Cargo.toml'), '--target', $Target, '--target-dir', $HelperTarget)
if ($Target -like '*-windows-msvc') {
    $BuildArguments += @('--config', "target.$Target.rustflags=['-C','target-feature=+crt-static']")
}
& cargo @BuildArguments
if ($LASTEXITCODE -ne 0) { throw 'Clipboard helper build failed.' }
$Output = Join-Path $Repository 'windows/src-tauri/binaries'
New-Item -ItemType Directory -Force -Path $Output | Out-Null
Copy-Item -LiteralPath (Join-Path $HelperTarget "$Target/release/tailsync-clipboard-helper.exe") -Destination (Join-Path $Output "tailsync-clipboard-helper-$Target.exe")
Write-Output "Clipboard helper prepared for $Target (required by lazy clipboard, revision-checked writes, and composite clipboard)."
