param([Parameter(Mandatory)][string]$HelperPath)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$HelperPath = (Resolve-Path -LiteralPath $HelperPath).ProviderPath
Add-Type -AssemblyName System.Runtime.WindowsRuntime
Add-Type -Namespace TailSyncTest -Name Clipboard -MemberDefinition @'
[DllImport("user32.dll")] public static extern int CountClipboardFormats();
[DllImport("user32.dll")] public static extern uint GetClipboardSequenceNumber();
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern uint RegisterClipboardFormat(string name);
[DllImport("user32.dll")] public static extern bool IsClipboardFormatAvailable(uint format);
[DllImport("user32.dll")] public static extern bool OpenClipboard(IntPtr owner);
[DllImport("user32.dll")] public static extern bool EmptyClipboard();
[DllImport("user32.dll")] public static extern bool CloseClipboard();
'@

$clipboard = [Windows.ApplicationModel.DataTransfer.Clipboard, Windows, ContentType=WindowsRuntime]
$historyResultType = [Windows.ApplicationModel.DataTransfer.ClipboardHistoryItemsResult, Windows, ContentType=WindowsRuntime]
$asTask = [System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.IsGenericMethod -and $_.GetParameters().Count -eq 1 -and
        $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
} | Select-Object -First 1

function Await-WinRt($Operation, [type]$ResultType) {
    $task = $asTask.MakeGenericMethod($ResultType).Invoke($null, @($Operation))
    if (!$task.Wait(4000)) { throw 'Timed out waiting for the Windows Clipboard service' }
    $task.Result
}

function Get-ClipboardHistory {
    $history = Await-WinRt ($clipboard::GetHistoryItemsAsync()) $historyResultType
    if ($history.Status -ne 'Success') { throw "Clipboard history status: $($history.Status)" }
    $history.Items
}

function BigEndian([byte[]]$Bytes) {
    if ([BitConverter]::IsLittleEndian) { [array]::Reverse($Bytes) }
    return ,$Bytes
}

function Write-Frame($Process, [byte]$Kind, [byte[]]$Body) {
    [byte[]]$frame = @($Kind) + (BigEndian ([BitConverter]::GetBytes([uint32]$Body.Length))) + $Body
    $stream = $Process.StandardInput.BaseStream
    $stream.Write($frame, 0, $frame.Length)
    $stream.Flush()
}

function Read-Exact($Stream, [int]$Length) {
    [byte[]]$bytes = New-Object byte[] $Length
    $offset = 0
    while ($offset -lt $Length) {
        $read = $Stream.ReadAsync($bytes, $offset, $Length - $offset)
        if (!$read.Wait(5000) -or $read.Result -eq 0) { throw 'Timed out or lost clipboard helper IPC' }
        $offset += $read.Result
    }
    return ,$bytes
}

function Read-Frame($Stream, [int]$Kind = -1) {
    if ($Kind -lt 0) { $Kind = (Read-Exact $Stream 1)[0] }
    $size = [BitConverter]::ToUInt32((BigEndian (Read-Exact $Stream 4)), 0)
    if ($size -gt 512) { throw "Unexpected helper event size: $size" }
    @{ Kind = $Kind; Body = Read-Exact $Stream $size }
}

if (![Environment]::UserInteractive) {
    throw 'Run on an interactive desktop with host clipboard sharing disabled'
}
if ([TailSyncTest.Clipboard]::CountClipboardFormats() -ne 0) {
    throw 'The test requires an empty clipboard; existing contents were not changed'
}
if ($clipboard::IsRoamingEnabled()) { throw 'Disable real account clipboard roaming before running this local smoke test' }

$settingsKey = 'HKCU:\Software\Microsoft\Clipboard'
$historySetting = 'EnableClipboardHistory'
$hadSettingsKey = Test-Path -LiteralPath $settingsKey
$beforeSetting = (Get-ItemProperty -LiteralPath $settingsKey -Name $historySetting -ErrorAction SilentlyContinue).EnableClipboardHistory
$historyWasEnabled = $clipboard::IsHistoryEnabled()
$helper = $null
$paste = $null
$controlItem = $null
$wroteClipboard = $false
try {
    if (!$historyWasEnabled) {
        if (!$hadSettingsKey) { $null = New-Item -Path $settingsKey -Force }
        $null = New-ItemProperty -LiteralPath $settingsKey -Name $historySetting -Value 1 -PropertyType DWord -Force
        for ($attempt = 0; $attempt -lt 20 -and !$clipboard::IsHistoryEnabled(); $attempt++) {
            Start-Sleep -Milliseconds 250
        }
        if (!$clipboard::IsHistoryEnabled()) { throw 'Windows did not enable clipboard history on the test desktop' }
    }

    $beforeIds = @((Get-ClipboardHistory) | ForEach-Object { $_.Id })
    $control = 'tailsync-history-control-' + [guid]::NewGuid().ToString('N')
    $data = [Windows.ApplicationModel.DataTransfer.DataPackage, Windows, ContentType=WindowsRuntime]::new()
    $data.SetText($control)
    $options = [Windows.ApplicationModel.DataTransfer.ClipboardContentOptions, Windows, ContentType=WindowsRuntime]::new()
    $options.IsAllowedInHistory = $true
    $options.IsRoamable = $false
    if (!$clipboard::SetContentWithOptions($data, $options)) { throw 'Could not write history control item' }
    $wroteClipboard = $true
    for ($attempt = 0; $attempt -lt 20 -and !$controlItem; $attempt++) {
        foreach ($item in (Get-ClipboardHistory)) {
            if ($item.Id -notin $beforeIds -and $item.Content.Contains('Text') -and
                (Await-WinRt ($item.Content.GetTextAsync()) ([string])) -eq $control) { $controlItem = $item; break }
        }
        if (!$controlItem) { Start-Sleep -Milliseconds 250 }
    }
    if (!$controlItem) { throw 'Positive control did not appear in Windows Clipboard History' }

    $helperStart = New-Object System.Diagnostics.ProcessStartInfo($HelperPath, '--lazy-serve')
    $helperStart.UseShellExecute = $false
    $helperStart.RedirectStandardInput = $true
    $helperStart.RedirectStandardOutput = $true
    $helperStart.CreateNoWindow = $true
    $helper = [System.Diagnostics.Process]::Start($helperStart)
    [byte[]]$registrationId = BigEndian ([BitConverter]::GetBytes([uint64]1))
    [byte[]]$offerId = [guid]::NewGuid().ToByteArray()
    [byte[]]$format = [Text.Encoding]::ASCII.GetBytes('CF_UNICODETEXT')
    [byte[]]$registration = $registrationId + $offerId + [guid]::NewGuid().ToByteArray() +
        [byte[]](@(255) * 8) + [byte[]]@(0, 1, 0, 1, 0, $format.Length) + $format
    Write-Frame $helper 6 $registration
    $stream = $helper.StandardOutput.BaseStream
    $registered = Read-Frame $stream
    if ($registered.Kind -ne 10 -or $registered.Body[24] -ne 0) { throw 'Native delayed registration failed' }

    $exclude = [TailSyncTest.Clipboard]::RegisterClipboardFormat('ExcludeClipboardContentFromMonitorProcessing')
    if ($exclude -eq 0 -or ![TailSyncTest.Clipboard]::IsClipboardFormatAvailable($exclude)) {
        throw 'The native clipboard is missing the history / roaming exclusion marker'
    }
    [byte[]]$firstKind = @(0)
    $pendingKind = $stream.ReadAsync($firstKind, 0, 1)
    for ($attempt = 0; $attempt -lt 8; $attempt++) {
        $history = @(Get-ClipboardHistory)
        if ($pendingKind.IsCompleted) { throw 'Windows read the delayed body without an explicit paste' }
        Start-Sleep -Milliseconds 250
    }

    $expected = 'tailsync-delayed-smoke-' + [guid]::NewGuid().ToString('N')
    $pasteStart = New-Object System.Diagnostics.ProcessStartInfo('powershell.exe', '-NoProfile -STA -NonInteractive -Command Get-Clipboard -Raw')
    $pasteStart.UseShellExecute = $false
    $pasteStart.RedirectStandardOutput = $true
    $pasteStart.CreateNoWindow = $true
    $paste = [System.Diagnostics.Process]::Start($pasteStart)
    $output = $paste.StandardOutput.ReadToEndAsync()
    if (!$pendingKind.Wait(5000) -or $pendingKind.Result -ne 1) { throw 'Explicit paste did not request the delayed body' }
    $request = Read-Frame $stream $firstKind[0]
    if ($request.Kind -ne 11 -or ($request.Body[8..15] -join ',') -ne ($registrationId -join ',')) {
        throw 'Unexpected native delayed render request'
    }
    [byte[]]$queuedId = BigEndian ([BitConverter]::GetBytes([uint64]2))
    [byte[]]$queuedOfferId = [guid]::NewGuid().ToByteArray()
    [byte[]]$queuedRevision = BigEndian ([BitConverter]::GetBytes([uint64][TailSyncTest.Clipboard]::GetClipboardSequenceNumber()))
    [byte[]]$queuedRegistration = $queuedId + $queuedOfferId + [guid]::NewGuid().ToByteArray() +
        $queuedRevision + [byte[]]@(0, 1, 0, 1, 0, $format.Length) + $format
    Write-Frame $helper 6 $queuedRegistration
    Write-Frame $helper 5 ($queuedId + $queuedOfferId)
    $cancelled = Read-Frame $stream
    if ($cancelled.Kind -ne 10 -or $cancelled.Body[24] -ne 2 -or
        ($cancelled.Body[0..23] -join ',') -ne (($queuedId + $queuedOfferId) -join ',')) {
        throw 'CancelRegister did not confirm the queued registration was untouched while rendering'
    }

    [byte[]]$response = $request.Body[0..7] + [byte[]]@(1) + [Text.Encoding]::Unicode.GetBytes($expected + [char]0)
    Write-Frame $helper 2 $response
    $provided = Read-Frame $stream
    if ($provided.Kind -ne 13 -or $provided.Body[32] -ne 1 -or !$output.Wait(5000) -or $output.Result.TrimEnd() -ne $expected) {
        throw 'Ordinary paste did not render the delayed content'
    }
    if ((Get-Clipboard -Raw) -ne $expected) {
        throw 'The cancelled registration displaced the rendered Unicode text on repaste'
    }
    Start-Sleep -Milliseconds 1500
    $afterIds = @((Get-ClipboardHistory) | ForEach-Object { $_.Id })
    $unexpected = @($afterIds | Where-Object { $_ -notin $beforeIds -and $_ -ne $controlItem.Id })
    if ($unexpected.Count -ne 0 -or $controlItem.Id -notin $afterIds) {
        throw 'The delayed clipboard item entered Windows Clipboard History or the control disappeared'
    }
    'PASS: Windows Clipboard History saved the control but not the Lazy entry; CancelRegister did not disturb the blocked render, and ordinary paste and repaste succeeded.'
} finally {
    if ($paste -and !$paste.HasExited) { $paste.Kill() }
    if ($helper -and !$helper.HasExited) {
        try { Write-Frame $helper 4 @(); if (!$helper.WaitForExit(2000)) { $helper.Kill() } }
        catch { if (!$helper.HasExited) { $helper.Kill() } }
    }
    if ($controlItem) { $null = $clipboard::DeleteItemFromHistory($controlItem) }
    if ($wroteClipboard -and [TailSyncTest.Clipboard]::OpenClipboard([IntPtr]::Zero)) {
        try { $null = [TailSyncTest.Clipboard]::EmptyClipboard() }
        finally { $null = [TailSyncTest.Clipboard]::CloseClipboard() }
    }
    if (!$historyWasEnabled) {
        if ($null -eq $beforeSetting) { Remove-ItemProperty -LiteralPath $settingsKey -Name $historySetting -ErrorAction SilentlyContinue }
        else { $null = New-ItemProperty -LiteralPath $settingsKey -Name $historySetting -Value $beforeSetting -PropertyType DWord -Force }
        if (!$hadSettingsKey -and (Test-Path -LiteralPath $settingsKey)) {
            $key = Get-Item -LiteralPath $settingsKey
            if ($key.ValueCount -eq 0 -and $key.SubKeyCount -eq 0) { Remove-Item -LiteralPath $settingsKey }
        }
    }
}
