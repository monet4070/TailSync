[CmdletBinding()]
param(
    [string]$Target = 'x86_64-pc-windows-msvc',
    [string]$OutputDirectory = 'release',
    [string]$BuildDirectory = 'target-package',
    [string]$CertificateThumbprint = $env:TAILSYNC_WINDOWS_CERTIFICATE_THUMBPRINT,
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [switch]$InstallDependencies,
    [switch]$SkipChecks,
    [switch]$SkipSmokeTest,
    [switch]$CompositeClipboard,
    [switch]$Release,
    [ValidateSet('community', 'trusted')]
    [string]$ReleaseTier = 'community'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Invoke-Checked {
    param(
        [Parameter(Mandatory)] [string]$FilePath,
        [Parameter()] [string[]]$Arguments = @()
    )

    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed with exit code ${LASTEXITCODE}: $FilePath $($Arguments -join ' ')"
    }
}

function Resolve-OutputPath {
    param(
        [Parameter(Mandatory)] [string]$BasePath,
        [Parameter(Mandatory)] [string]$RequestedPath
    )

    if ([System.IO.Path]::IsPathRooted($RequestedPath)) {
        return [System.IO.Path]::GetFullPath($RequestedPath)
    }
    return [System.IO.Path]::GetFullPath((Join-Path $BasePath $RequestedPath))
}

function Resolve-WindowsSignTool {
    if (![string]::IsNullOrWhiteSpace($env:TAURI_WINDOWS_SIGNTOOL_PATH)) {
        return (Get-Item -LiteralPath $env:TAURI_WINDOWS_SIGNTOOL_PATH).FullName
    }
    $command = Get-Command 'signtool.exe' -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($null -ne $command) { return $command.Source }

    $kitsRoot = Get-ItemPropertyValue -Path 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' `
        -Name 'KitsRoot10' -ErrorAction SilentlyContinue
    if ($kitsRoot) {
        $architecture = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
        $sdkTool = Get-ChildItem -Path (Join-Path $kitsRoot "bin\*\$architecture\signtool.exe") -File |
            Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
            Select-Object -First 1
        if ($null -ne $sdkTool) { return $sdkTool.FullName }
    }
    throw 'Windows SDK SignTool is required. Set TAURI_WINDOWS_SIGNTOOL_PATH if it is installed in a custom location.'
}

function Get-ArtifactSignatureStatus {
    param(
        [Parameter(Mandatory)] [System.IO.FileInfo]$File,
        [switch]$Required
    )

    try {
        $signature = Get-AuthenticodeSignature -LiteralPath $File.FullName
        if ($Required) {
            if ($signature.Status -ne [System.Management.Automation.SignatureStatus]::Valid) {
                throw "Authenticode verification returned $($signature.Status)."
            }
            if ($signature.SignatureType -ne 'Authenticode' -or
                $signature.SignerCertificate.Thumbprint -ne $CertificateThumbprint -or
                $signature.SignerCertificate.Subject -eq $signature.SignerCertificate.Issuer -or
                $null -eq $signature.TimeStamperCertificate) {
                throw 'Expected an embedded signature from the configured non-self-signed certificate and a trusted timestamp.'
            }
        }
        $status = $signature.PSObject.Properties['Status']
        if ($null -eq $status) {
            throw 'Authenticode status is unavailable in this PowerShell host.'
        }
        return $status.Value.ToString()
    }
    catch {
        if ($Required) {
            throw "Trusted signature check failed for $($File.Name): $($_.Exception.Message)"
        }
        return 'Unavailable'
    }
}

function Get-ArtifactSha256 {
    param(
        [Parameter(Mandatory)] [System.IO.FileInfo]$File
    )

    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = $sha256.ComputeHash([System.IO.File]::ReadAllBytes($File.FullName))
        return ([System.BitConverter]::ToString($bytes) -replace '-', '').ToLowerInvariant()
    }
    finally {
        $sha256.Dispose()
    }
}

function New-ArtifactRecord {
    param(
        [Parameter(Mandatory)] [string]$Kind,
        [Parameter(Mandatory)] [System.IO.FileInfo]$File
    )

    $signature = Get-ArtifactSignatureStatus -File $File -Required:($Release -and $ReleaseTier -eq 'trusted')
    [ordered]@{
        kind = $Kind
        file = $File.Name
        bytes = $File.Length
        sha256 = Get-ArtifactSha256 -File $File
        signature = $signature
    }
}

function Convert-HexToBytes {
    param(
        [Parameter(Mandatory)] [string]$Hex
    )

    if (($Hex.Length % 2) -ne 0 -or $Hex -notmatch '^[0-9a-fA-F]+$') {
        throw 'Hex input must contain an even number of hexadecimal characters.'
    }
    [byte[]]$bytes = [byte[]]::new([int]($Hex.Length / 2))
    for ($index = 0; $index -lt $bytes.Length; $index++) {
        $bytes[$index] = [System.Convert]::ToByte($Hex.Substring($index * 2, 2), 16)
    }
    return $bytes
}

function New-SmokeRemotePairingLink {
    # A short-lived, structurally valid invite lets the packaged smoke test
    # exercise the Windows-only single-instance/deep-link path without using a
    # real peer or persisting a reusable capability.
    $payload = [System.Collections.Generic.List[byte]]::new()
    $payload.AddRange([System.Text.Encoding]::ASCII.GetBytes('TSI1'))
    $payload.Add([byte]1)
    $payload.Add([byte]0)

    [byte[]]$expires = [System.BitConverter]::GetBytes(
        [UInt64]([System.DateTimeOffset]::UtcNow.ToUnixTimeSeconds() + 120)
    )
    if ([System.BitConverter]::IsLittleEndian) {
        [System.Array]::Reverse($expires)
    }
    $payload.AddRange($expires)
    [byte[]]$endpointId = Convert-HexToBytes -Hex `
        '5866666666666666666666666666666666666666666666666666666666666666'
    $payload.AddRange($endpointId)

    [byte[]]$inviteId = New-Object byte[] 16
    [byte[]]$secret = New-Object byte[] 32
    [System.Security.Cryptography.RandomNumberGenerator]::Fill($inviteId)
    [System.Security.Cryptography.RandomNumberGenerator]::Fill($secret)
    $payload.AddRange($inviteId)
    $payload.AddRange($secret)

    $encoded = [System.Convert]::ToBase64String($payload.ToArray()).TrimEnd('=')
    $encoded = $encoded.Replace('+', '-').Replace('/', '_')
    return "tailsync://pair/v1/$encoded"
}

if ($env:OS -ne 'Windows_NT') {
    throw 'This packaging script must run on Windows.'
}

$trustedSigning = $Release -and $ReleaseTier -eq 'trusted'
if ($Release) {
    foreach ($requiredValue in @(
        @{ Name = 'TAURI_SIGNING_PRIVATE_KEY'; Value = $env:TAURI_SIGNING_PRIVATE_KEY }
    )) {
        if ([string]::IsNullOrWhiteSpace([string]$requiredValue.Value)) {
            throw "$($requiredValue.Name) is required for every published release."
        }
    }
}
if ($trustedSigning -and $CertificateThumbprint -notmatch '^[0-9A-Fa-f]{40}$') {
    throw 'A 40-digit TAILSYNC_WINDOWS_CERTIFICATE_THUMBPRINT is required for a trusted release.'
}

$scriptRoot = Split-Path -Parent $PSCommandPath
$windowsRoot = (Resolve-Path -LiteralPath (Join-Path $scriptRoot '..')).Path
$repositoryRoot = (Resolve-Path -LiteralPath (Join-Path $windowsRoot '..')).Path
$tauriRoot = Join-Path $windowsRoot 'src-tauri'
$manifestPath = Join-Path $tauriRoot 'Cargo.toml'
$configPath = Join-Path $tauriRoot 'tauri.conf.json'
$lockPath = Join-Path $tauriRoot 'Cargo.lock'
$sharedManifest = Join-Path $repositoryRoot 'shared\rust-core\Cargo.toml'
$updaterPublicKeyPath = Join-Path $repositoryRoot 'shared\updater.pub'
$tauriCli = Join-Path $windowsRoot 'node_modules\.bin\tauri.cmd'
$targetDirectory = Resolve-OutputPath -BasePath $tauriRoot -RequestedPath $BuildDirectory
$releaseDirectory = Resolve-OutputPath -BasePath $windowsRoot -RequestedPath $OutputDirectory

$initialSourceStatus = @(& git -C $repositoryRoot status --porcelain --untracked-files=all 2>$null)
if ($LASTEXITCODE -ne 0) {
    throw "Could not inspect the source tree at $repositoryRoot."
}

function Assert-StoredZipArchive {
    param(
        [Parameter(Mandatory)] [string]$Path,
        [Parameter(Mandatory)] [string[]]$ExpectedEntries
    )

    # tauri-plugin-updater intentionally compiles zip support without any
    # decompressor features. Windows updater archives must therefore use the
    # ZIP "stored" method (0), even though the installer inside is already
    # compressed and Compress-Archive defaults to deflate (8).
    [byte[]]$bytes = [System.IO.File]::ReadAllBytes($Path)
    $eocd = -1
    for ($index = $bytes.Length - 22; $index -ge [Math]::Max(0, $bytes.Length - 65557); $index--) {
        if ([System.BitConverter]::ToUInt32($bytes, $index) -eq 0x06054b50) {
            $eocd = $index
            break
        }
    }
    if ($eocd -lt 0) {
        throw "Updater archive has no ZIP end-of-central-directory record: $Path"
    }

    $entryCount = [System.BitConverter]::ToUInt16($bytes, $eocd + 10)
    $offset = [int][System.BitConverter]::ToUInt32($bytes, $eocd + 16)
    $entryNames = [System.Collections.Generic.List[string]]::new()
    for ($entryIndex = 0; $entryIndex -lt $entryCount; $entryIndex++) {
        if ($offset + 46 -gt $bytes.Length -or
            [System.BitConverter]::ToUInt32($bytes, $offset) -ne 0x02014b50) {
            throw "Updater archive has an invalid ZIP central-directory entry: $Path"
        }
        $method = [System.BitConverter]::ToUInt16($bytes, $offset + 10)
        $nameLength = [System.BitConverter]::ToUInt16($bytes, $offset + 28)
        $extraLength = [System.BitConverter]::ToUInt16($bytes, $offset + 30)
        $commentLength = [System.BitConverter]::ToUInt16($bytes, $offset + 32)
        $name = [System.Text.Encoding]::UTF8.GetString($bytes, $offset + 46, $nameLength)
        if ($method -ne 0) {
            throw "Updater archive entry '$name' uses ZIP compression method $method; Tauri requires stored entries (method 0)."
        }
        $entryNames.Add($name)
        $offset += 46 + $nameLength + $extraLength + $commentLength
    }
    foreach ($expectedEntry in $ExpectedEntries) {
        if (!$entryNames.Contains($expectedEntry)) {
            throw "Updater archive is missing required entry '$expectedEntry'."
        }
    }
}
if ($Release -and $initialSourceStatus.Count -gt 0) {
    throw "Release packaging requires a clean source tree:`n$($initialSourceStatus -join "`n")"
}

$requiredFiles = @(
    $manifestPath,
    $configPath,
    $lockPath,
    $sharedManifest,
    $updaterPublicKeyPath,
    (Join-Path $windowsRoot 'package-lock.json'),
    (Join-Path $windowsRoot 'history.html'),
    (Join-Path $windowsRoot 'favorites.html'),
    (Join-Path $windowsRoot 'settings.html'),
    (Join-Path $windowsRoot 'preview.html'),
    (Join-Path $windowsRoot 'src\history-main.tsx'),
    (Join-Path $windowsRoot 'src\favorites-main.tsx'),
    (Join-Path $windowsRoot 'src\settings-main.tsx'),
    (Join-Path $windowsRoot 'src\preview-main.tsx')
)
foreach ($requiredFile in $requiredFiles) {
    if (!(Test-Path -LiteralPath $requiredFile -PathType Leaf)) {
        throw "Required packaging input is missing: $requiredFile"
    }
}

foreach ($command in @('node', 'npm', 'cargo', 'rustc')) {
    if (!(Get-Command $command -ErrorAction SilentlyContinue)) {
        throw "Required command is not available on PATH: $command"
    }
}

Push-Location $windowsRoot
try {
    if ($InstallDependencies -or !(Test-Path -LiteralPath $tauriCli -PathType Leaf)) {
        Write-Host 'Installing locked frontend dependencies...'
        Invoke-Checked -FilePath 'npm' -Arguments @('ci')
    }
    if (!(Test-Path -LiteralPath $tauriCli -PathType Leaf)) {
        throw "Local Tauri CLI is missing after npm ci: $tauriCli"
    }

    $config = Get-Content -Raw -LiteralPath $configPath | ConvertFrom-Json
    $version = [string]$config.version
    $productName = [string]$config.productName
    if ([string]::IsNullOrWhiteSpace($version) -or [string]::IsNullOrWhiteSpace($productName)) {
        throw 'tauri.conf.json must define productName and version.'
    }
    if ($config.build.frontendDist -ne '../dist') {
        throw "Unexpected frontendDist for the current layout: $($config.build.frontendDist)"
    }

    Write-Host "Packaging $productName $version for $Target"
    Invoke-Checked -FilePath 'cargo' -Arguments @(
        'metadata', '--locked', '--no-deps', '--format-version', '1',
        '--manifest-path', $manifestPath
    )

    if (!$SkipChecks) {
        Write-Host 'Checking generated contracts...'
        Invoke-Checked -FilePath 'node' -Arguments @(
            (Join-Path $repositoryRoot 'shared\schema\generate-settings.mjs'), '--check'
        )

        Write-Host 'Checking cross-platform contracts...'
        & (Join-Path $scriptRoot 'check_cross_platform_sync.ps1') `
            -WinRoot $windowsRoot `
            -MacRoot (Join-Path $repositoryRoot 'macos')

        Write-Host 'Running frontend lint and tests...'
        Invoke-Checked -FilePath 'npm' -Arguments @('run', 'lint')
        Invoke-Checked -FilePath 'npm' -Arguments @('test')

        Write-Host 'Building frontend assets required by the Tauri context...'
        Invoke-Checked -FilePath 'npm' -Arguments @('run', 'build')

        Write-Host 'Running shared history and database upgrade tests...'
        $coreTestArguments = @('test', '--locked', '--manifest-path', $sharedManifest, '--lib', 'db::tests::')
        if ($CompositeClipboard) { $coreTestArguments += @('--features', 'protocol-composite-clipboard') }
        Invoke-Checked -FilePath 'cargo' -Arguments $coreTestArguments

        Write-Host 'Running Windows Rust tests...'
        $testArguments = @('test', '--locked', '--manifest-path', $manifestPath, '--lib')
        if ($CompositeClipboard) { $testArguments += @('--features', 'protocol-composite-clipboard') }
        Invoke-Checked -FilePath 'cargo' -Arguments $testArguments
    }

    New-Item -ItemType Directory -Path $releaseDirectory -Force | Out-Null
    New-Item -ItemType Directory -Path $targetDirectory -Force | Out-Null

    $previousTargetDirectory = $env:CARGO_TARGET_DIR
    $previousCi = $env:CI
    $previousSignTool = $env:TAURI_WINDOWS_SIGNTOOL_PATH
    $bundleConfigPath = $null
    try {
        $env:CARGO_TARGET_DIR = $targetDirectory
        $env:CI = 'true'
        Write-Host 'Building the clipboard helper sidecar...'
        & (Join-Path $scriptRoot 'build-composite-helper.ps1') -Target $Target
        Write-Host 'Building the release binary and NSIS installer...'
        $buildArguments = @('build', '--target', $Target, '--bundles', 'nsis', '--ci')
        if ($CompositeClipboard) {
            $buildArguments += @('--features', 'protocol-composite-clipboard')
        }
        $configuration = [ordered]@{
            bundle = [ordered]@{
                externalBin = @('binaries/tailsync-clipboard-helper')
            }
        }
        if ($trustedSigning) {
            $signTool = Resolve-WindowsSignTool
            $env:TAURI_WINDOWS_SIGNTOOL_PATH = $signTool
            $configuration.bundle.windows = [ordered]@{
                certificateThumbprint = $CertificateThumbprint
                digestAlgorithm = 'sha256'
                timestampUrl = $TimestampUrl
                tsp = $true
            }
        } else {
            $buildArguments += '--no-sign'
        }
        if ($configuration.bundle.Count -gt 0) {
            # Passing JSON through tauri.cmd strips its quotes in Windows
            # PowerShell. Use a file so both hosts receive the same config.
            $bundleConfigPath = Join-Path $targetDirectory 'tailsync-bundle-config.json'
            [System.IO.File]::WriteAllText(
                $bundleConfigPath,
                ($configuration | ConvertTo-Json -Depth 5),
                [System.Text.UTF8Encoding]::new($false)
            )
            $buildArguments += @('--config', $bundleConfigPath)
        }
        Invoke-Checked -FilePath $tauriCli -Arguments $buildArguments
    }
    finally {
        $env:TAURI_WINDOWS_SIGNTOOL_PATH = $previousSignTool
        if ($null -ne $bundleConfigPath) {
            Remove-Item -LiteralPath $bundleConfigPath -Force -ErrorAction SilentlyContinue
        }
        if ($null -eq $previousTargetDirectory) {
            Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_TARGET_DIR = $previousTargetDirectory
        }
        if ($null -eq $previousCi) {
            Remove-Item Env:CI -ErrorAction SilentlyContinue
        } else {
            $env:CI = $previousCi
        }
    }

    $targetRelease = Join-Path $targetDirectory "$Target\release"
    $portableSource = Join-Path $targetRelease 'tailsync.exe'
    if (!(Test-Path -LiteralPath $portableSource -PathType Leaf)) {
        throw "Tauri did not produce the release executable: $portableSource"
    }
    $installerSource = Get-ChildItem -LiteralPath (Join-Path $targetRelease 'bundle\nsis') `
        -Filter '*.exe' -File |
        Sort-Object LastWriteTimeUtc -Descending |
        Select-Object -First 1
    if ($null -eq $installerSource) {
        throw 'Tauri did not produce an NSIS installer.'
    }

    $architecture = if ($Target.StartsWith('aarch64-')) { 'arm64' } else { 'x64' }
    $portablePath = Join-Path $releaseDirectory "$productName-$version-Windows-$architecture-portable.exe"
    $installerPath = Join-Path $releaseDirectory "$productName-$version-Windows-$architecture-setup.exe"
    Copy-Item -LiteralPath $portableSource -Destination $portablePath -Force
    Copy-Item -LiteralPath $installerSource.FullName -Destination $installerPath -Force

    $helperSource = if ($trustedSigning) {
        Join-Path $tauriRoot "binaries\tailsync-clipboard-helper-$Target.exe"
    } else {
        Join-Path $targetRelease 'tailsync-clipboard-helper.exe'
    }
    if (!(Test-Path -LiteralPath $helperSource -PathType Leaf)) {
        throw "Tauri did not produce the clipboard sidecar: $helperSource"
    }
    $helperPortablePath = Join-Path $releaseDirectory 'tailsync-clipboard-helper.exe'
    Copy-Item -LiteralPath $helperSource -Destination $helperPortablePath -Force
    if ($trustedSigning) {
        Invoke-Checked -FilePath $signTool -Arguments @(
            'sign', '/fd', 'SHA256', '/sha1', $CertificateThumbprint, '/d', $productName,
            '/tr', $TimestampUrl, '/td', 'SHA256', $portablePath
        )
    }

    $portableFile = Get-Item -LiteralPath $portablePath
    $installerFile = Get-Item -LiteralPath $installerPath
    $helperPortableFile = Get-Item -LiteralPath $helperPortablePath
    $artifacts = @(
        (New-ArtifactRecord -Kind 'portable' -File $portableFile),
        (New-ArtifactRecord -Kind 'nsis-installer' -File $installerFile),
        (New-ArtifactRecord -Kind 'clipboard-helper' -File $helperPortableFile)
    )
    $updaterPath = $null
    $updaterSignaturePath = $null
    if ($Release) {
        Write-Host 'Building and signing the downgrade-resistant updater archive...'
        $updaterPath = Join-Path $releaseDirectory "$productName-$version-Windows-$architecture.nsis.zip"
        $updaterSignaturePath = "$updaterPath.sig"
        $updaterStaging = Join-Path ([System.IO.Path]::GetTempPath()) `
            ('tailsync-updater-' + [guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path $updaterStaging | Out-Null
        try {
            Copy-Item -LiteralPath $installerPath -Destination (Join-Path $updaterStaging $installerFile.Name)
            $metadata = [ordered]@{
                schema = 1
                product = $productName
                version = $version
            } | ConvertTo-Json -Compress
            $metadataPath = Join-Path $updaterStaging 'tailsync-update.json'
            [System.IO.File]::WriteAllText(
                $metadataPath,
                $metadata,
                [System.Text.UTF8Encoding]::new($false)
            )
            Remove-Item -LiteralPath $updaterPath, $updaterSignaturePath -Force -ErrorAction SilentlyContinue
            Compress-Archive -LiteralPath @(
                (Join-Path $updaterStaging $installerFile.Name),
                $metadataPath
            ) -DestinationPath $updaterPath -CompressionLevel NoCompression
            Assert-StoredZipArchive -Path $updaterPath -ExpectedEntries @(
                $installerFile.Name,
                'tailsync-update.json'
            )
            Invoke-Checked -FilePath $tauriCli -Arguments @('signer', 'sign', $updaterPath)
            if (!(Test-Path -LiteralPath $updaterSignaturePath -PathType Leaf)) {
                throw "Tauri signer did not produce $updaterSignaturePath"
            }
        }
        finally {
            $resolvedStaging = (Resolve-Path -LiteralPath $updaterStaging).Path
            $systemTemp = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath())
            if (!$resolvedStaging.StartsWith($systemTemp, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Refusing to remove unexpected updater staging directory: $resolvedStaging"
            }
            Remove-Item -LiteralPath $resolvedStaging -Recurse -Force
        }
        $updaterFile = Get-Item -LiteralPath $updaterPath
        $updaterSignatureFile = Get-Item -LiteralPath $updaterSignaturePath
        $artifacts += [ordered]@{
            kind = 'updater'
            file = $updaterFile.Name
            bytes = $updaterFile.Length
            sha256 = Get-ArtifactSha256 -File $updaterFile
            signature = $updaterSignatureFile.Name
        }
        $artifacts += [ordered]@{
            kind = 'updater-signature'
            file = $updaterSignatureFile.Name
            bytes = $updaterSignatureFile.Length
            sha256 = Get-ArtifactSha256 -File $updaterSignatureFile
            signature = $null
        }
        $updaterPlatform = if ($Target.StartsWith('aarch64-')) {
            'windows-aarch64'
        } else {
            'windows-x86_64'
        }
        $releaseFragment = [ordered]@{
            schema = 1
            product = $productName
            version = $version
            platform = $updaterPlatform
            artifact = $updaterFile.Name
            signatureFile = $updaterSignatureFile.Name
        }
        $releaseFragmentPath = Join-Path $releaseDirectory "release-$updaterPlatform.json"
        $releaseFragment | ConvertTo-Json -Depth 3 | Set-Content `
            -LiteralPath $releaseFragmentPath -Encoding utf8
    }
    $checksumPath = Join-Path $releaseDirectory "$productName-$version-Windows-$architecture.sha256"
    $checksumLines = $artifacts | ForEach-Object { "$($_.sha256) *$($_.file)" }
    Set-Content -LiteralPath $checksumPath -Value $checksumLines -Encoding ascii

    # Keep a full commit identity in the release evidence. Short hashes are
    # convenient in logs but cannot prove that a tag and its final artifacts
    # came from the same commit.
    $commit = (& git -C $repositoryRoot rev-parse HEAD 2>$null)
    if ($LASTEXITCODE -ne 0) { $commit = $null }
    $sourceStatus = @(& git -C $repositoryRoot status --porcelain --untracked-files=all 2>$null)
    if ($LASTEXITCODE -ne 0) {
        throw "Could not inspect the source tree after packaging."
    }
    $dirty = $sourceStatus.Count -gt 0
    if ($dirty) {
        Write-Warning "Packaging left the source tree dirty:`n$($sourceStatus -join "`n")"
    }
    if ($Release -and $dirty) {
        throw "Release packaging modified the source tree; refusing to publish dirty provenance."
    }
    $lockDigest = ((Get-FileHash -Algorithm SHA256 -LiteralPath $lockPath).Hash).ToLowerInvariant()
    $manifest = [ordered]@{
        product = $productName
        version = $version
        target = $Target
        compositeClipboard = [bool]$CompositeClipboard
        releaseTier = if ($Release) { $ReleaseTier } else { 'development' }
        builtAtUtc = [DateTime]::UtcNow.ToString('o')
        sourceCommit = $commit
        sourceDirty = $dirty
        cargoLockSha256 = $lockDigest
        rustc = (& rustc --version)
        node = (& node --version)
        tauri = (& $tauriCli --version)
        artifacts = $artifacts
    }
    $buildManifestPath = Join-Path $releaseDirectory "$productName-$version-Windows-$architecture-build.json"
    $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $buildManifestPath -Encoding utf8

    if (!$SkipSmokeTest) {
        Write-Host 'Running an isolated portable executable smoke test...'
        $smokeRoot = Join-Path ([System.IO.Path]::GetTempPath()) `
            ('tailsync-package-smoke-' + [guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path $smokeRoot | Out-Null
        $previousDataDirectory = $env:TAILSYNC_DATA_DIR
        $process = $null
        $secondaryProcess = $null
        try {
            $env:TAILSYNC_DATA_DIR = $smokeRoot
            Write-Host 'Checking the packaged clipboard helper...'
            Invoke-Checked -FilePath $portablePath -Arguments @('--tailsync-clipboard-helper-check')
            # S6-P0-1: assert the legacy local API port is free before launch, so a
            # listener observed later can be attributed to TailSync and not to an
            # unrelated process on the runner.
            $legacyApiPort = 19889
            # Never let an unavailable or erroring cmdlet silently disable this
            # gate: fall back to netstat in that case rather than returning an
            # empty listener set.
            try {
                if (Get-Command Get-NetTCPConnection -ErrorAction SilentlyContinue) {
                    $preExistingListeners = @(Get-NetTCPConnection -State Listen -LocalPort $legacyApiPort -ErrorAction Stop)
                } else {
                    $preExistingListeners = @(netstat -ano -p tcp | Select-String 'LISTENING' | Select-String ":$legacyApiPort\s")
                }
            } catch {
                $preExistingListeners = @(netstat -ano -p tcp | Select-String 'LISTENING' | Select-String ":$legacyApiPort\s")
            }
            if ($preExistingListeners.Count -gt 0) {
                throw "TCP port $legacyApiPort is already in use before the packaged smoke test; cannot attribute a listener to TailSync."
            }
            $process = Start-Process -FilePath $portablePath -WindowStyle Hidden -PassThru
            Start-Sleep -Seconds 4
            $process.Refresh()
            if ($process.HasExited) {
                throw "Packaged executable exited during smoke test with code $($process.ExitCode)."
            }

            # S6-P0-1: the packaged Windows app must not start the legacy JSON TCP
            # API; Windows UI traffic goes over Tauri invoke/event IPC.
            try {
                if (Get-Command Get-NetTCPConnection -ErrorAction SilentlyContinue) {
                    $tailSyncListeners = @(Get-NetTCPConnection -State Listen -ErrorAction Stop |
                        Where-Object { $_.LocalPort -eq $legacyApiPort -and $_.OwningProcess -eq $process.Id })
                } else {
                    $tailSyncListeners = @(netstat -ano -p tcp | Select-String 'LISTENING' |
                        Select-String ":$legacyApiPort\s" | Select-String "\s$($process.Id)$")
                }
            } catch {
                $tailSyncListeners = @(netstat -ano -p tcp | Select-String 'LISTENING' |
                    Select-String ":$legacyApiPort\s" | Select-String "\s$($process.Id)$")
            }
            if ($tailSyncListeners.Count -gt 0) {
                throw "Packaged TailSync is listening on the legacy local API port 127.0.0.1:$legacyApiPort; the Windows app must use Tauri invoke/event IPC instead."
            }

            Write-Host 'REMEDIATION_GATE_PASS S6-P0-1'

            Write-Host 'Exercising packaged single-instance remote-pairing deep link...'
            $smokeLink = New-SmokeRemotePairingLink
            $secondaryProcess = Start-Process `
                -FilePath $portablePath `
                -ArgumentList @($smokeLink) `
                -WindowStyle Hidden `
                -PassThru
            Wait-Process -Id $secondaryProcess.Id -Timeout 10 -ErrorAction Stop
            $secondaryProcess.Refresh()
            if (!$secondaryProcess.HasExited) {
                throw 'Packaged deep-link launch did not hand off to the existing instance.'
            }
            $process.Refresh()
            if ($process.HasExited) {
                throw 'Existing packaged instance exited while accepting a remote-pairing deep link.'
            }
        }
        finally {
            if ($null -ne $secondaryProcess -and !$secondaryProcess.HasExited) {
                Stop-Process -Id $secondaryProcess.Id -Force
                Wait-Process -Id $secondaryProcess.Id -Timeout 10 -ErrorAction SilentlyContinue
            }
            if ($null -ne $process -and !$process.HasExited) {
                Stop-Process -Id $process.Id -Force
                Wait-Process -Id $process.Id -Timeout 10 -ErrorAction SilentlyContinue
            }
            if ($null -eq $previousDataDirectory) {
                Remove-Item Env:TAILSYNC_DATA_DIR -ErrorAction SilentlyContinue
            } else {
                $env:TAILSYNC_DATA_DIR = $previousDataDirectory
            }
            $resolvedSmokeRoot = (Resolve-Path -LiteralPath $smokeRoot).Path
            $systemTemp = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath())
            if (!$resolvedSmokeRoot.StartsWith($systemTemp, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Refusing to remove unexpected smoke-test directory: $resolvedSmokeRoot"
            }
            for ($attempt = 1; $attempt -le 5; $attempt++) {
                try {
                    Remove-Item -LiteralPath $resolvedSmokeRoot -Recurse -Force -ErrorAction Stop
                    break
                }
                catch {
                    if ($attempt -eq 5) { throw }
                    Start-Sleep -Milliseconds (200 * $attempt)
                }
            }
        }
    }

    Write-Host ''
    Write-Host 'Windows package completed:'
    Write-Host "  Portable:  $portablePath"
    Write-Host "  Installer: $installerPath"
    if ($Release) {
        Write-Host "  Updater:   $updaterPath"
        Write-Host "  Signature: $updaterSignaturePath"
    }
    Write-Host "  Checksums: $checksumPath"
    Write-Host "  Manifest:  $buildManifestPath"
    if ($Release -and $ReleaseTier -eq 'community') {
        Write-Host '  Platform trust: Community build (no Authenticode certificate)'
    } elseif ($Release -and $ReleaseTier -eq 'trusted') {
        Write-Host '  Platform trust: Trusted build (Authenticode verified)'
    }
}
finally {
    Pop-Location
}
