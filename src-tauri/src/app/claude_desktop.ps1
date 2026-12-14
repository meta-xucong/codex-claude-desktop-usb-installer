$ErrorActionPreference = 'Stop'
$connection = $env:CAM_CLAUDE_CONNECTION
Remove-Item Env:CAM_CLAUDE_CONNECTION -ErrorAction SilentlyContinue
$action = $env:CAM_CLAUDE_ACTION
$base = Join-Path $env:LOCALAPPDATA 'CodexAppManager\claude-desktop'
$desktopLocal = Join-Path $base 'user-data\Local'
$desktopRoaming = Join-Path $base 'user-data\Roaming'
$env:CLAUDE_CONFIG_DIR = Join-Path $base 'user-data\Code'
$helper = Join-Path $base 'Get-UsbClaudeCredential.ps1'
$nativeHelper = Join-Path $base 'Get-UsbClaudeCredential.exe'
$bundledVersion = '6.28899.6.0'
$record = Join-Path $base 'connection.json'
$library = Join-Path $desktopLocal 'Claude-3p\configLibrary'
$profileId = '00000000-0000-4000-8000-000000157210'
$profilePath = Join-Path $library ($profileId + '.json')
$metaPath = Join-Path $library '_meta.json'
$machineRoot = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'CodexUsbClaudeDesktop'
$selection = Join-Path $base 'desktop-version'
$journal = Join-Path $base 'desktop-pending.json'
$failure = 27
$sharedReady = Join-Path $base 'shared\ready-v1'

function Show-InstallStep([string]$name) {
    if (!$env:CAM_CLAUDE_PROGRESS -or $action -cne 'prepare') { return }
    try {
        if (!$script:progressStream) {
            $script:progressStream = [IO.FileStream]::new($env:CAM_CLAUDE_PROGRESS,
                [IO.FileMode]::CreateNew, [IO.FileAccess]::Write,
                ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete), 16, [IO.FileOptions]::DeleteOnClose)
        }
        $bytes = [Text.Encoding]::ASCII.GetBytes($name.PadRight(16))
        $script:progressStream.Position = 0
        $script:progressStream.Write($bytes, 0, $bytes.Length)
        $script:progressStream.Flush()
    } catch { } # Display telemetry cannot affect the worker result.
}

function SyncShared($kind) {
    $python = Join-Path $env:CAM_CLAUDE_CODEX_HOME 'codex-agent-kit\runtime\python-env\Scripts\python.exe'
    $mutex = [Threading.Mutex]::new($false, 'Local\CodexAppManagerClaudeShared')
    $locked = $false
    try {
        try { $locked = $mutex.WaitOne() } catch [Threading.AbandonedMutexException] { $locked = $true }
        if ($kind -ceq 'capabilities') { SetMissingBrowserDefault }
        $parts = switch ($kind) {
            'prepare' { 'skills','connections' }
            'capabilities' { 'skills','connections' }
            default { $kind }
        }
        foreach ($part in $parts) {
            if ($kind -ceq 'prepare') { Show-InstallStep $part }
            $script:failure = @{skills=36;models=37;connections=38}[$part]
            & $python -I -c "import os;exec(os.environ.pop('CAM_CLAUDE_SHARED'))" $part (Join-Path $runtime 'claude.exe') $profilePath $base
            if ($LASTEXITCODE -ne 0) { throw 'Claude capability sync failed' }
        }
        if ($kind -in 'prepare','capabilities') {
            if ($kind -ceq 'prepare') { Show-InstallStep 'finalize' }
            # Preserve the outstanding provider migration until ConfigureDesktopProvider runs.
            if (!$legacyModels -or $action -in 'open','prepare') {
                PutText $sharedReady ($env:CAM_CLAUDE_ID + '|' + $env:CAM_CLAUDE_PIPE + '|shared-v4')
            }
        }
    } catch {
        if ($kind -ne 'models' -and (!$legacyModels -or $action -in 'open','prepare')) {
            try { PutText $sharedReady ($env:CAM_CLAUDE_ID+'|'+$env:CAM_CLAUDE_PIPE+'|components-pending') } catch { }
        }
        throw
    } finally {
        if ($locked) { $mutex.ReleaseMutex() }
        $mutex.Dispose()
    }
}

# Component repair reports these failures separately from desktop activation.
function SyncForDesktop($kind) {
    try { SyncShared $kind } catch { Write-Verbose "Claude components need repair." }
}

function RuntimeReady {
    $exe = Get-Item -LiteralPath (Join-Path $runtime 'claude.exe') -ErrorAction SilentlyContinue
    return ($exe -and $exe.VersionInfo.ProductVersion -eq [string]$codeVersion -and
        (Test-Path -LiteralPath (Join-Path $runtime '.verified') -PathType Leaf) -and
        ($classic -or (Test-Path -LiteralPath (Join-Path $runtime '.payload') -PathType Leaf)))
}
function ReadJson($path) {
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        Get-Content -LiteralPath $path -Raw -Encoding UTF8 | ConvertFrom-Json
    }
}
function SelectedProfileMatches($profile = (ReadJson $profilePath)) {
    $meta = ReadJson $metaPath
    return ($meta.appliedId -ceq $profileId -and $profile.inferenceCredentialHelper -iin @($helper,$nativeHelper) -and
        $profile.inferenceProvider -ceq 'gateway' -and ($profile.inferenceGatewayBaseUrl -ceq 'https://404token.xyz' -or
            $profile.inferenceGatewayBaseUrl -cmatch '^http://127\.0\.0\.1:[1-9][0-9]{3,4}$') -and
        !$profile.inferenceGatewayApiKey)
}
function ProfileReady([switch]$alreadySelected) {
    if (!$alreadySelected -and !(SelectedProfileMatches)) { return $false }
    foreach ($dir in 'Claude','Claude-3p') {
        $desktop = ReadJson (Join-Path $desktopLocal "$dir\claude_desktop_config.json")
        if ($desktop.deploymentMode -cne '3p') { return $false }
    }
    return $true
}
function ConfigureDesktopProvider {
    $previous = if (SelectedProfileMatches) {ReadJson $profilePath}
    if (!$previous -and ![IO.File]::Exists($profilePath) -and [IO.File]::Exists($record)) {
        # Import only this installer's previously selected provider preferences.
        $oldLibrary = Join-Path $env:LOCALAPPDATA 'Claude-3p\configLibrary'
        $old = ReadJson (Join-Path $oldLibrary ($profileId+'.json'))
        if ((ReadJson (Join-Path $oldLibrary '_meta.json')).appliedId -ceq $profileId -and
            $old.inferenceProvider -ceq 'gateway' -and !$old.inferenceGatewayApiKey -and
            $old.inferenceCredentialHelper -iin @($helper,$nativeHelper) -and
            ($old.inferenceGatewayBaseUrl -ceq 'https://404token.xyz' -or $old.inferenceGatewayBaseUrl -cmatch '^http://127\.0\.0\.1:[1-9][0-9]{3,4}$')) { $previous=$old }
    }
    $start = [Diagnostics.ProcessStartInfo]::new($env:CAM_CLAUDE_SWITCH, '--usb-prepare-claude-desktop')
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.EnvironmentVariables['CODEX_USB_CCSWITCH_MODE'] = 'usb'
    $start.EnvironmentVariables['LOCALAPPDATA'] = $desktopLocal
    $start.EnvironmentVariables['CCSWITCH_USB_CODEX_HOME'] = $env:CAM_CLAUDE_CODEX_HOME
    $start.EnvironmentVariables['CODEX_USB_EXPECTED_CODEX_HOME'] = $env:CAM_CLAUDE_CODEX_HOME
    $start.EnvironmentVariables['CCSWITCH_404TOKEN_DEVICE_KEY'] = $connection
    $p = [Diagnostics.Process]::Start($start)
    try {
        $p.WaitForExit()
        if ($p.ExitCode -ne 0 -or !(ProfileReady)) { throw 'Desktop provider unavailable' }
        if ($previous) {
            $profile = ReadJson $profilePath
            foreach ($field in 'inferenceModels','modelDiscoveryEnabled','inferenceGatewayBaseUrl') {
                if ($previous.PSObject.Properties[$field]) { $profile | Add-Member -Force NoteProperty $field $previous.$field }
            }
            foreach ($setting in $previous.PSObject.Properties) {
                if ($setting.Name -like 'builtinBrowser*' -or $setting.Name -eq 'coworkEgressAllowedHosts') {
                    $profile | Add-Member -Force NoteProperty $setting.Name $setting.Value
                }
            }
            if ($previous.inferenceGatewayBaseUrl -clike 'http://127.0.0.1:*') {$profile.inferenceCredentialHelper=$previous.inferenceCredentialHelper}
            PutText $profilePath ($profile|ConvertTo-Json -Depth 32)
        }
    } finally { $p.Dispose() }
}
function PutText($path, $text) {
    $tmp = $path + '.' + [guid]::NewGuid().ToString('N') + '.tmp'
    try {
        [IO.File]::WriteAllText($tmp, $text, [Text.UTF8Encoding]::new($false))
        if ([IO.File]::Exists($path)) { [IO.File]::Replace($tmp,$path,[NullString]::Value) }
        else { [IO.File]::Move($tmp,$path) }
    } finally { if ([IO.File]::Exists($tmp)) { [IO.File]::Delete($tmp) } }
}
function SetMissingBrowserDefault {
    $profile = ReadJson $profilePath
    if ($null -eq $profile.PSObject.Properties['builtinBrowserEnabled']) {
        $profile | Add-Member -NotePropertyName builtinBrowserEnabled -NotePropertyValue $true
        PutText $profilePath ($profile | ConvertTo-Json -Depth 32)
    }
}
function InstallNativeCredentialHost([switch]$forModelRelay) {
    $bytes = [Convert]::FromBase64String($env:CAM_CLAUDE_HELPER_EXE)
    if (!$bytes.Length) {throw 'Missing native credential helper'}
    Remove-Item Env:CAM_CLAUDE_HELPER_EXE
    $tmp = $nativeHelper+'.'+[guid]::NewGuid().ToString('N')+'.tmp'
    try {
        [IO.File]::WriteAllBytes($tmp,$bytes)
        if ([IO.File]::Exists($nativeHelper)) {[IO.File]::Replace($tmp,$nativeHelper,[NullString]::Value)} else {[IO.File]::Move($tmp,$nativeHelper)}
    } finally { if ([IO.File]::Exists($tmp)) { [IO.File]::Delete($tmp) } }
    $connectionRecord = ReadJson $record
    $connectionRecord | Add-Member -Force NoteProperty credentialHostVersion 3
    if ($forModelRelay) { $connectionRecord | Add-Member -Force NoteProperty modelRelayHelperVersion 2 }
    PutText $record ($connectionRecord | ConvertTo-Json -Compress)
}
function SetDesktopHelper {
    $profile=ReadJson $profilePath
    if ($profile.inferenceCredentialHelper -inotIn @($helper,$nativeHelper)) {throw 'Unmanaged credential helper'}
    $required=$helper
    if ($classic -or $profile.inferenceGatewayBaseUrl -clike 'http://127.0.0.1:*') {
        $required=$nativeHelper
        if (![IO.File]::Exists($nativeHelper) -or (ReadJson $record).credentialHostVersion -ne 3) {
            if (!$env:CAM_CLAUDE_HELPER_EXE) {exit 52}
            InstallNativeCredentialHost
        }
    }
    if ($profile.inferenceCredentialHelper -ine $required) {
        $profile.inferenceCredentialHelper=$required
        PutText $profilePath ($profile|ConvertTo-Json -Depth 32)
    }
}
# An explicit inferenceModels list takes precedence over Desktop's own gateway discovery.
function TestNativeModelRow($row) {
    $id = if ($row -is [string]) {$row} else {$row.name}
    return $id -match '(^|/|\.anthropic\.)claude-[^/]*$' -and
        $id -notmatch '^local-extra[-/]|(^|/)claude-sonnet-5-5-alchemy-structured$'
}
function SetNativeDefaults([switch]$refresh) {
    $mutex = [Threading.Mutex]::new($false, 'Local\CodexAppManagerClaudeShared')
    $locked = $false
    try {
        try { $locked = $mutex.WaitOne() } catch [Threading.AbandonedMutexException] { $locked = $true }
        $profile = ReadJson $profilePath
        if (!$profile -or $profile.inferenceCredentialHelper -inotIn @($helper,$nativeHelper)) {return}
        $statePath = Join-Path $base 'native-defaults.json'
        $state = ReadJson $statePath
        $rows = @($profile.inferenceModels | Where-Object {$_})
        $current = ConvertTo-Json -InputObject $rows -Depth 16 -Compress
        $owned = $state -and $profile.modelDiscoveryEnabled -eq $false -and $current -ceq (ConvertTo-Json -InputObject @($state.models) -Depth 16 -Compress)
        # A power loss between the receipt and profile writes can leave the previous owned list.
        $resume = $state -and $state.identity -ceq $env:CAM_CLAUDE_ID -and $profile.modelDiscoveryEnabled -eq $false -and
            $state.PSObject.Properties['previous'] -and $current -ceq (ConvertTo-Json -InputObject @($state.previous) -Depth 16 -Compress)
        if ($resume -and !$owned) {
            if (@($state.models).Count) {$profile | Add-Member -Force NoteProperty inferenceModels @($state.models)}
            else {$profile.PSObject.Properties.Remove('inferenceModels')}
            PutText $profilePath ($profile | ConvertTo-Json -Depth 32)
            $rows = @($state.models)
            $owned = $true
        }
        if ($state -and $state.PSObject.Properties['previous'] -and $owned) {
            $state.PSObject.Properties.Remove('previous')
            PutText $statePath ($state | ConvertTo-Json -Depth 16)
        }
        if (!$owned -and ($rows.Count -or $profile.modelDiscoveryEnabled -eq $false)) {
            # The legacy first add copied catalog candidates too. Only the matching
            # receipt can distinguish those rows from a user's deliberate additions.
            $cleanupExtras = $refresh -or $action -ceq 'prepare'
            $alchemy = 'claude-sonnet-5-5-alchemy-structured'
            if (@($rows | Where-Object {if ($cleanupExtras) {!(TestNativeModelRow $_)} else {$_ -ceq $alchemy -or $_.name -ceq $alchemy}}).Count) {
                $receipt = ReadJson (Join-Path $base 'shared\models.json')
                $original = @($receipt.original.inferenceModels | Where-Object {$_})
                $originalIsSeed = $original.Count -gt 0 -and $state.identity -ceq $env:CAM_CLAUDE_ID -and
                    (ConvertTo-Json -InputObject $original -Depth 16 -Compress) -ceq (ConvertTo-Json -InputObject @($state.models) -Depth 16 -Compress)
                if ($receipt -and !$receipt.pending -and (!$original.Count -or $originalIsSeed) -and
                    $receipt.applied.inferenceModels -and $current -ceq (ConvertTo-Json -InputObject @($receipt.applied.inferenceModels) -Depth 16 -Compress)) {
                    $keep = @($receipt.added | ForEach-Object {if ($_ -is [string]) {$_} else {$_.name}})
                    $first = if ($rows[0] -is [string]) {$rows[0]} else {$rows[0].name}
                    $seedFirst = if ($originalIsSeed) {if ($original[0] -is [string]) {$original[0]} else {$original[0].name}}
                    if (!$originalIsSeed -or $seedFirst -cne $first -or $receipt.preferred -ceq $first) {$keep += $first}
                    $filtered = @($rows | Where-Object {
                        $name = if ($_ -is [string]) {$_} else {$_.name}
                        $name -cin $keep -or (!$cleanupExtras -and $name -cne $alchemy) -or (TestNativeModelRow $_)
                    })
                    if ($filtered.Count -ne $rows.Count) {
                        if (!$filtered.Count) {$filtered = @('claude-sonnet-5-5','claude-opus-5-5','claude-haiku-5-5')}
                        if ($originalIsSeed) {
                            $receipt.original.inferenceModels = @($original | Where-Object {TestNativeModelRow $_})
                        }
                        $receipt | Add-Member -Force NoteProperty before $receipt.applied
                        $pending = ($receipt.applied | ConvertTo-Json -Depth 32 | ConvertFrom-Json)
                        $pending.inferenceModels = $filtered
                        $receipt | Add-Member -Force NoteProperty pending $pending
                        $receiptPath = Join-Path $base 'shared\models.json'
                        PutText $receiptPath ($receipt | ConvertTo-Json -Depth 32)
                        $profile.inferenceModels = $filtered
                        PutText $profilePath ($profile | ConvertTo-Json -Depth 32)
                        $receipt.applied = $pending
                        $receipt.PSObject.Properties.Remove('before')
                        $receipt.PSObject.Properties.Remove('pending')
                        PutText $receiptPath ($receipt | ConvertTo-Json -Depth 32)
                    }
                }
            }
            return
        }
        $raw = if ($refresh) {$env:CAM_CLAUDE_MODEL_REQUEST} else {$env:CAM_CLAUDE_NATIVE_DEFAULTS}
        if (!$refresh -and $owned -and $state.identity -ceq $env:CAM_CLAUDE_ID) {
            if ($action -cne 'prepare') {return}
            # Older gateways marked some third-party routes as Claude defaults.
            # Only an unchanged manager seed can be corrected without removing a user selection.
            $nativeRows = @($rows | Where-Object {TestNativeModelRow $_})
            if ($nativeRows.Count -eq $rows.Count) {return}
            $raw = if ($nativeRows.Count) {ConvertTo-Json -InputObject $nativeRows -Depth 16 -Compress} else {'null'}
        }
        if (!$raw) {
            if ($profile.inferenceGatewayAuthScheme -ceq 'x-api-key') {exit 50}
            exit 49
        }
        $offline = $raw -ceq 'null'
        if ($offline -and $owned -and $state.identity -ceq $env:CAM_CLAUDE_ID -and $null -eq $nativeRows) {return}
        # Fresh offline installs can still open the desktop. Refresh replaces this
        # temporary seed with the bound account's directory when connectivity returns.
        $models = if (!$offline) {ConvertFrom-Json $raw}
        $models = @($models | Where-Object {$_ -and (TestNativeModelRow $_)})
        if (!$models.Count) {
            $offline = $true
            $models = @('claude-sonnet-5-5','claude-opus-5-5','claude-haiku-5-5')
        }
        if ($models.Count -gt 200) {throw 'Claude native model directory exceeds the supported profile size'}
        if ($models.Count) { $profile | Add-Member -Force NoteProperty inferenceModels $models }
        else { $profile.PSObject.Properties.Remove('inferenceModels') }
        $profile | Add-Member -Force NoteProperty modelDiscoveryEnabled $false
        $next = @{identity=$env:CAM_CLAUDE_ID; models=$models; offline=$offline}
        if ($owned) {$next.previous = $rows}
        PutText $statePath ($next | ConvertTo-Json -Depth 16)
        PutText $profilePath ($profile | ConvertTo-Json -Depth 32)
        if ($next.ContainsKey('previous')) {
            $next.Remove('previous')
            PutText $statePath ($next | ConvertTo-Json -Depth 16)
        }
    } finally {
        if ($locked) {$mutex.ReleaseMutex()}
        $mutex.Dispose()
    }
}
function RunningApp($exe) {
    $session=[Diagnostics.Process]::GetCurrentProcess().SessionId
    @(Get-Process Claude -ErrorAction SilentlyContinue | Where-Object {
        $_.SessionId -eq $session -and $_.Path -ieq $exe
    })
}
# Recover a temporary protocol handler left by the previous MSIX seed worker.
$protocolClass = 'Software\Classes\claude'
$protocolSubkeys = @('', '\shell', '\shell\open', '\shell\open\command')
function SeedProtocolBackup($stageExe) {
    Join-Path $base ((Split-Path (Split-Path $stageExe) -Leaf) + '.protocol.json')
}
function RestoreSeedProtocol($finishedExe) {
    $user = [Microsoft.Win32.Registry]::CurrentUser
    $key = $user.OpenSubKey($protocolClass + '\shell\open\command')
    $command = try {
        if ($key -and $key.GetValueNames() -contains '' -and $key.GetValueKind('') -eq 'String') {
            $key.GetValue('',$null,'DoNotExpandEnvironmentNames')
        }
    } finally { if ($key) { $key.Dispose() } }
    # Accept only the exact command shape and temporary directory made by
    # SeedRuntime. An existing user handler or a newly selected app wins.
    $temp = [regex]::Escape([IO.Path]::GetTempPath().TrimEnd('\') + '\')
    $pathPattern = $temp + 'CodexUsbClaude-[0-9a-f]{32}\\Claude\.exe'
    if ($command -isnot [string] -or $command -notmatch ('^(?:"(?<exe>' + $pathPattern +
        ')"|(?<exe>' + $pathPattern + ')) -- "%1"\z')) {
        if ($finishedExe) { [IO.File]::Delete((SeedProtocolBackup $finishedExe)) }
        return
    }
    $stageExe = $Matches['exe']
    if ($finishedExe -and $finishedExe -ine $stageExe) {
        [IO.File]::Delete((SeedProtocolBackup $finishedExe))
        return
    }
    $protocolBackup = SeedProtocolBackup $stageExe
    $backup = ReadJson $protocolBackup
    if (Test-Path -LiteralPath $stageExe) {
        if (!$backup -or @(RunningApp $stageExe).Count) { return }
    }
    # Restore metadata first and the command last. Only undo values that still
    # have the contents written by Electron. Older releases kept no snapshot.
    foreach ($i in @(0,3)) {
        $key = $user.OpenSubKey($protocolClass + $protocolSubkeys[$i], $true)
        if (!$key) { continue }
        try {
            $written = if ($i -eq 0) { @{''='URL:claude'; 'URL Protocol'=''} } else { @{''=$command} }
            foreach ($name in $written.Keys) {
                $now = $key.GetValue($name,$null,'DoNotExpandEnvironmentNames')
                if ($now -isnot [string] -or $now -cne $written[$name] -or $key.GetValueKind($name) -ne 'String') { continue }
                $old = if ($backup) { $backup.keys[$i].values | Where-Object name -eq $name }
                if ($null -eq $old) { $key.DeleteValue($name,$false); continue }
                $data = $old.data
                if ($old.kind -eq 'Binary' -or $old.kind -eq 'None') { $data = [byte[]]$data }
                if ($old.kind -eq 'MultiString') { $data = [string[]]$data }
                $key.SetValue($name,$data,[Microsoft.Win32.RegistryValueKind]$old.kind)
            }
        } finally { $key.Dispose() }
    }
    for ($i = 3; $i -ge 0; $i--) {
        if ($backup -and $backup.keys[$i].present) { continue }
        $path = $protocolClass + $protocolSubkeys[$i]
        $key = $user.OpenSubKey($path)
        if (!$key) { continue }
        try { $empty = $key.ValueCount -eq 0 -and $key.SubKeyCount -eq 0 } finally { $key.Dispose() }
        if ($empty) { $user.DeleteSubKey($path,$false) }
    }
    [IO.File]::Delete($protocolBackup)
}
function SelectDesktop([string]$v) {
    if ($v -cnotmatch '^\d+\.\d+\.\d+\.0$' -or ([version]$v).ToString() -cne $v) {throw 'Invalid desktop version'}
    $folder=Join-Path $machineRoot $v
    $pair=ReadJson (Join-Path $folder 'release.json')
    if (!$pair -or $pair.desktop -cne $v -or $pair.code -cnotmatch '^\d+\.\d+\.\d+$' -or $pair.archive -cnotmatch '^[a-f0-9]{64}$') {throw 'Desktop pair unavailable'}
    $script:exe=Join-Path $folder 'app\claude.exe'
    if (![IO.File]::Exists($exe)) {throw 'Missing desktop executable'}
    $script:codeVersion=[version]($pair.code+'.0')
    $script:runtime=Join-Path $desktopLocal ('Claude-3p\claude-code\'+$pair.code+'\'+$pair.archive.Substring(0,12))
    $script:classic = $v -ceq '1.4758.0.0'
    $script:selectedPair = $v+'/'+$pair.code
    if ($classic) { $script:runtime=Join-Path $desktopLocal ('Claude-3p\claude-code\'+$pair.code) }
}
function FindClassicGit {
    foreach ($dir in @((Join-Path $env:ProgramFiles 'Git'),(Join-Path $env:LOCALAPPDATA 'Programs\Git'))) {
        if ([IO.File]::Exists((Join-Path $dir 'cmd\git.exe')) -and [IO.File]::Exists((Join-Path $dir 'bin\bash.exe'))) { return $dir }
    }
}
function InstallClassicRuntime {
    $release = Join-Path $machineRoot '1.4758.0.0'
    if (!(RuntimeReady)) {
        [void][IO.Directory]::CreateDirectory($runtime)
        $tmp = Join-Path $runtime ([guid]::NewGuid().ToString('N')+'.tmp')
        $dest = Join-Path $runtime 'claude.exe'
        try {
            [IO.File]::Copy((Join-Path $release 'code.exe'),$tmp)
            if ((Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash -ine 'e18c7dcfad4a3f5d33d202ec2dde630b648cf5b41622154d6210e793c7cceadc') {throw 'Incorrect Code executable'}
            if ([IO.File]::Exists($dest)) {[IO.File]::Replace($tmp,$dest,[NullString]::Value)} else {[IO.File]::Move($tmp,$dest)}
            PutText (Join-Path $runtime '.verified') ''
        } finally { if ([IO.File]::Exists($tmp)) { [IO.File]::Delete($tmp) } }
    }
}
function EnsureGit($release) {
    $dir = FindClassicGit
    if (!$dir) {
        $setup = Join-Path $release 'Git-2.56.1-64-bit.exe'
        if ((Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash -ine 'c330c72e10b408cc39994bfefdb63542b0d93d21699325c3e0bd874af8a5a559') {throw 'Git installer mismatch'}
        $p = Start-Process -FilePath $setup -ArgumentList '/CURRENTUSER /VERYSILENT /NORESTART /SUPPRESSMSGBOXES /SP-' -Wait -PassThru -WindowStyle Hidden
        if ($p.ExitCode -ne 0) {$script:failure=51; throw 'Git installation failed'}
        $dir = FindClassicGit
    }
    if (!$dir) {$script:failure=51; throw 'Git unavailable'}
    foreach ($tool in 'cmd\git.exe','bin\bash.exe') {
        & (Join-Path $dir $tool) --version | Out-Null
        if ($LASTEXITCODE -ne 0) {$script:failure=51; throw 'Git or Bash unavailable'}
    }
}
function OtherDesktopRunning([string]$allowCurrent) {
    $session=[Diagnostics.Process]::GetCurrentProcess().SessionId
    $other=$false
    # The Code CLI also uses claude.exe. Compare only known desktop images.
    foreach ($p in @(Get-Process Claude -ErrorAction SilentlyContinue | Where-Object SessionId -eq $session)) {
        $path=$p.Path
        if ($allowCurrent -and $path -ieq $allowCurrent) {return $false}
        if ($path -and ($path.StartsWith($machineRoot+'\',[StringComparison]::OrdinalIgnoreCase) -or
            $path.StartsWith((Join-Path $env:LOCALAPPDATA 'AnthropicClaude\app-'),[StringComparison]::OrdinalIgnoreCase) -or
            $path -match '\\WindowsApps\\Claude_[^\\]+_pzs8sxrjxfjjc\\app\\Claude\.exe$')) {
            if (!$allowCurrent) {return $true}
            $other=$true
        }
    }
    return $other
}
function WaitForDesktop($path,[switch]$seed) {
    SetNativeDefaults
    $info=[Diagnostics.ProcessStartInfo]::new($path)
    $info.WorkingDirectory=Split-Path $path
    $info.UseShellExecute=$false
    # Signed Desktop uses LocalAppData for 3p; Electron and Code also have their own stores.
    $info.EnvironmentVariables['LOCALAPPDATA'] = $desktopLocal
    $info.EnvironmentVariables['APPDATA'] = $desktopRoaming
    $desktopData = Join-Path $desktopLocal 'Claude-3p'
    $info.EnvironmentVariables['CLAUDE_USER_DATA_DIR'] = $desktopData
    $info.Arguments = '--user-data-dir="' + $desktopData + '"'
    $gitDir = if ($classic) { FindClassicGit }
    if ($gitDir) {
        $info.EnvironmentVariables['CLAUDE_CODE_GIT_BASH_PATH'] = Join-Path $gitDir 'bin\bash.exe'
        $info.EnvironmentVariables['PATH'] = (Join-Path $gitDir 'cmd')+';'+$env:PATH
    }
    $started=[Diagnostics.Process]::Start($info)
    $clock=[Diagnostics.Stopwatch]::StartNew()
    try {
        do {
            $apps=@(RunningApp $path)
            $window=$apps | Where-Object { $_.MainWindowHandle -ne 0 -and $_.Responding } | Select-Object -First 1
            if ($window -and !$seed) { return $window.Id }
            if ($window -and (RuntimeReady)) { return }
            if ($started.HasExited -and !$apps.Count) {throw 'Desktop exited'}
            Start-Sleep -Milliseconds 300
        } while ($clock.Elapsed.TotalSeconds -lt $(if ($seed) {300} else {40}))
        throw 'Desktop not ready'
    } finally {
        if ($seed) {
            # Called only with no desktop instance, under the manager operation lock.
            $mine=@(RunningApp $path)
            foreach ($p in $mine) {if ($p.MainWindowHandle) {[void]$p.CloseMainWindow()}}
            foreach ($p in $mine) {
                try {if (!$p.HasExited -and !$p.WaitForExit(3000)) {$p.Kill(); [void]$p.WaitForExit(3000)}} catch {if (!$p.HasExited) {throw}}
            }
        }
        $started.Dispose()
    }
}
function TestPickerTarget($target, $profile, [switch]$allowMigration) {
    $mode = (ConvertFrom-Json $env:CAM_CLAUDE_PICKER_PAIRS).PSObject.Properties[$target].Value
    if ($mode -cne 'mixed') {return $false}
    if ($allowMigration) {return $true}
    foreach ($entry in $profile.inferenceModels) {
        $id = if ($entry -is [string]) {$entry} else {$entry.name}
        $alias = $id -cmatch '^(local-extra/claude-(sonnet|opus|haiku)-5-5|local-extra-([0-9a-f]{2})+/claude-sonnet-5-5)$'
        if (!$alias -and $id -match '(^|/|\.anthropic\.)claude-[^/]*$' -and $id -notmatch '(^|/)claude-sonnet-5-5-alchemy-structured$') {continue}
        if ($alias) {continue}
        return $false
    }
    return $true
}
function CompleteSelection($item) {
    $item = [pscustomobject]$item
    if (OtherDesktopRunning) {exit 21}
    try {
        $script:failure=25
        SelectDesktop $item.to
        $profile = ReadJson $profilePath
        $migrate = $item.from -and $item.from -cne $item.to -and !(TestPickerTarget $selectedPair $profile)
        if ($migrate -and !(TestPickerTarget $selectedPair $profile -allowMigration)) {
            # A resumed transaction may already have switched helpers before the interruption.
            SelectDesktop $item.from
            SetDesktopHelper
            PutText $selection $item.from
            [IO.File]::Delete($journal)
            exit 53
        }
        if ($migrate) {
            if (!$env:CAM_CLAUDE_MODEL_REQUEST) {exit 55}
            if ((ReadJson $record).modelRelayHelperVersion -ne 2 -or ![IO.File]::Exists($nativeHelper)) {
                InstallNativeCredentialHost -forModelRelay
            }
        }
        SetDesktopHelper
        if ($classic) {InstallClassicRuntime; EnsureGit (Join-Path $machineRoot '1.4758.0.0')}
        elseif ($item.to -ceq $bundledVersion -and !(FindClassicGit)) {EnsureGit $env:CAM_CLAUDE_MEDIA}
        WaitForDesktop $exe -seed
        if (!(RuntimeReady)) {throw 'Code unavailable'}
        $script:failure=27
        if ($item.from -and $item.from -ne $item.to) {SyncForDesktop 'prepare'}
        if ($migrate -and !(TestPickerTarget $selectedPair (ReadJson $profilePath))) {
            $receiptPath = Join-Path $base 'shared\models.json'
            if (!$item.modelBackup) {
                $item | Add-Member NoteProperty modelBackup @{
                    rows=$profile.inferenceModels; url=$profile.inferenceGatewayBaseUrl
                    helper=$profile.inferenceCredentialHelper
                    receipt=if ([IO.File]::Exists($receiptPath)) {[IO.File]::ReadAllText($receiptPath)}
                }
                PutText $journal ($item | ConvertTo-Json -Depth 64 -Compress)
            }
            $request = ConvertFrom-Json $env:CAM_CLAUDE_MODEL_REQUEST
            $request | Add-Member NoteProperty relayHelper $nativeHelper
            $env:CAM_CLAUDE_MODEL_REQUEST=$request | ConvertTo-Json -Depth 32 -Compress
            SyncShared 'models'
        }
        PutText $selection $item.to
        [IO.File]::Delete($journal)
    } catch {
        if ($item.from -and $item.from -ne $item.to) {
            SelectDesktop $item.from
            if ($item.modelBackup) {
                $restore = ReadJson $profilePath
                $restore.inferenceModels=$item.modelBackup.rows
                $restore.inferenceGatewayBaseUrl=$item.modelBackup.url
                $restore.inferenceCredentialHelper=$item.modelBackup.helper
                PutText $profilePath ($restore | ConvertTo-Json -Depth 64)
                $receiptPath = Join-Path $base 'shared\models.json'
                if ($null -eq $item.modelBackup.receipt) {[IO.File]::Delete($receiptPath)}
                else {PutText $receiptPath $item.modelBackup.receipt}
            }
            SetDesktopHelper
            if (!(RuntimeReady)) {WaitForDesktop $exe -seed}
            if (!(RuntimeReady)) {exit 33}
            SyncForDesktop 'prepare'
            PutText $selection $item.from
            [IO.File]::Delete($journal)
            exit 35
        }
        throw
    }
}
try {
    $syncOnly=$action -in @('models','defaults','skills','connections','capabilities')
    if ($syncOnly -and ![IO.File]::Exists($record)) {exit 28}
    foreach ($path in 'HKLM:\SOFTWARE\Policies\Claude','HKCU:\SOFTWARE\Policies\Claude') {
        $policy=Get-Item -LiteralPath $path -ErrorAction SilentlyContinue
        if ($policy -and @($policy.GetValueNames() -match '^(inference|bootstrap|deploymentMode)').Count) {exit 20}
    }
    $currentProfile=ReadJson $profilePath
    $ours=SelectedProfileMatches $currentProfile
    if (!$ours -and (Test-Path -LiteralPath $library) -and @(Get-ChildItem -LiteralPath $library -File).Count) {exit 20}
    $active=if ([IO.File]::Exists($selection)) {[IO.File]::ReadAllText($selection)}
    $installed=$active -cmatch '^\d+\.\d+\.\d+\.0$' -and [IO.File]::Exists((Join-Path $machineRoot ($active+'\release.json')))
    if ($installed) {SelectDesktop $active}
    $prev=ReadJson $record
    $same=$ours -and $prev.identity -ceq $env:CAM_CLAUDE_ID -and $prev.pipe -ceq $env:CAM_CLAUDE_PIPE -and (ProfileReady -alreadySelected) -and [IO.File]::Exists($helper)
    # Older uninstallers left Claude's cached binding behind after removing both local account stores.
    if ($same -and $action -in 'status','open') {
        $hostConfig = Join-Path $env:LOCALAPPDATA 'CodexAppManager\usb-codex-home\config.toml'
        $switchDb = Join-Path $env:USERPROFILE '.cc-switch\cc-switch.db'
        if (![IO.File]::Exists($hostConfig) -and ![IO.File]::Exists($switchDb)) { $same=$false }
    }
    $ready=$installed -and $same -and (RuntimeReady)
    if ($ready) {
        $expectedHelper=if ($classic -or $currentProfile.inferenceGatewayBaseUrl -clike 'http://127.0.0.1:*') {$nativeHelper} else {$helper}
        $ready=$currentProfile.inferenceCredentialHelper -ieq $expectedHelper -and [IO.File]::Exists($expectedHelper)
    }
    $pending=ReadJson $journal
    $bindingStamp=$env:CAM_CLAUDE_ID+'|'+$env:CAM_CLAUDE_PIPE
    $sharedStamp=try { if ([IO.File]::Exists($sharedReady)) {[IO.File]::ReadAllText($sharedReady)} } catch { $null }
    $legacyModels=$same -and $sharedStamp -ceq $bindingStamp
    $legacyConnections=$same -and $sharedStamp -ceq ($bindingStamp+'|shared-v3')
    $legacyShared=$legacyConnections -or $legacyModels -or ($same -and $sharedStamp -ceq ($bindingStamp+'|models-v2'))
    if ($action -ceq 'status') {
        if ($pending) {exit 14}
        if (!$installed) {exit 10}
        if ($ready -and $sharedStamp -ceq ($bindingStamp+'|shared-v4')) {exit 12}
        if ($ready) {exit 15}
        exit 11
    }
    if ($syncOnly) {
        if (!$same -or $pending -or !$ready) {exit 28}
        if ($action -ceq 'defaults') {
            SetNativeDefaults -refresh
        } else {
            if ($action -ceq 'models') {
                $request = ConvertFrom-Json $env:CAM_CLAUDE_MODEL_REQUEST
                if ($request.relayUrl) {
                    if (![IO.File]::Exists($nativeHelper) -or $prev.modelRelayHelperVersion -ne 2) {
                        if (!$env:CAM_CLAUDE_HELPER_EXE) {exit 52}
                        InstallNativeCredentialHost -forModelRelay
                    }
                    $request | Add-Member -Force NoteProperty relayHelper $nativeHelper
                    $env:CAM_CLAUDE_MODEL_REQUEST=$request|ConvertTo-Json -Compress -Depth 32
                }
            }
            SyncShared $action
            if ($action -ceq 'models' -and (ConvertFrom-Json $env:CAM_CLAUDE_MODEL_REQUEST).operation -ceq 'reset') {SetNativeDefaults}
        }
        exit 0
    }
    if ($action -ceq 'open') {
        if ($pending -or !$ready) {exit 28}
        if ($classic -and $prev.credentialHostVersion -ne 3) {
            if (!$env:CAM_CLAUDE_HELPER_EXE) {exit 52}
            InstallNativeCredentialHost
        }
        RestoreSeedProtocol
        if (OtherDesktopRunning $exe) {exit 21}
        if ($legacyShared) {
            if ($env:CAM_CLAUDE_PREPARE_PART -cne 'upgrade-shared') {exit 48}
            if ($legacyModels) {
                if (!$connection) {exit 29}
                $failure=29; ConfigureDesktopProvider
            }
            if ($legacyConnections) {
                try {
                    SyncShared 'connections'
                    PutText $sharedReady ($bindingStamp+'|shared-v4')
                } catch { Write-Verbose "Claude connections need repair." }
            } else { SyncForDesktop 'prepare' }
        }
        $failure=26; $windowPid=WaitForDesktop $exe; exit (0x40000000 -bor [int]$windowPid)
    }
    if ($action -ceq 'update') {
        if (!$installed -or !$same) {exit 28}
        if (!$pending -and $env:CAM_CLAUDE_EXPECTED_PAIR -ceq 'recover') {exit 54}
        if (OtherDesktopRunning) {exit 21}
        if ($pending) {CompleteSelection $pending; exit 0}
        if (!$ready) {exit 28}
        if (!$env:CAM_CLAUDE_STAGED_VERSION) {
            if (!(TestPickerTarget $env:CAM_CLAUDE_EXPECTED_PAIR $currentProfile -allowMigration)) {exit 53}
            exit 47
        }
        if ([version]$env:CAM_CLAUDE_STAGED_VERSION -le [version]$active) {exit 13}
        $pending=@{from=$active;to=$env:CAM_CLAUDE_STAGED_VERSION}
        PutText $journal ($pending|ConvertTo-Json -Compress)
        CompleteSelection $pending; exit 0
    }
    if ($action -cne 'prepare') {exit 27}
    if ($env:CAM_CLAUDE_PREPARE_PART -ceq 'runtime') {
        if (!$same) {exit 28}
        if ($pending) {CompleteSelection $pending}
        if (![IO.File]::Exists($selection)) {exit 28}
        SelectDesktop ([IO.File]::ReadAllText($selection))
        if (!(RuntimeReady)) {if (OtherDesktopRunning) {exit 21}; if ($classic) {InstallClassicRuntime; EnsureGit (Join-Path $machineRoot '1.4758.0.0')}; WaitForDesktop $exe -seed}
        else {SetNativeDefaults}
        SyncForDesktop 'prepare'; exit 0
    }
    if (!$connection) {exit 27}
    $useBundled=$env:CAM_CLAUDE_USE_BUNDLED -ceq '1'
    if ($useBundled -and $pending -and $pending.to -cne $bundledVersion) {exit 33}
    $target=if ($pending) {$pending.to} elseif ($installed -and !$useBundled -and [version]$active -ge [version]$bundledVersion) {$active} else {$bundledVersion}
    if ((!$ready -or $pending -or $active -cne $target) -and (OtherDesktopRunning)) {exit 21}
    if ($target -cnotmatch '^\d+\.\d+\.\d+\.0$') {exit 33}
    Show-InstallStep 'register'
    if (![IO.File]::Exists((Join-Path $machineRoot ($target+'\release.json')))) {
        if ($target -ne $bundledVersion) {exit 33}
        if ($env:CAM_CLAUDE_STAGED_VERSION) {exit 24}
        exit 41
    }
    [void][IO.Directory]::CreateDirectory($base)
    RestoreSeedProtocol
    Show-InstallStep 'profile'
    if (!$same) {
        $sealed=ConvertFrom-SecureString (ConvertTo-SecureString $connection -AsPlainText -Force)
        $failure=29; ConfigureDesktopProvider; $failure=27
        PutText $record (@{identity=$env:CAM_CLAUDE_ID;pipe=$env:CAM_CLAUDE_PIPE;credential=$sealed}|ConvertTo-Json -Compress)
    } elseif ($legacyModels) {
        $failure=29; ConfigureDesktopProvider; $failure=27
    }
    SetMissingBrowserDefault
    # Existing MSIX users may have a helper that only recognizes WindowsApps.
    if (![IO.File]::Exists($helper) -or [IO.File]::ReadAllText($helper) -cne $env:CAM_CLAUDE_HELPER_BODY) {PutText $helper $env:CAM_CLAUDE_HELPER_BODY}
    # For a pending replacement, CompleteSelection switches the helper while
    # holding the same rollback journal as the desktop selection.
    if (!$pending -and (!$installed -or $active -ceq $target)) {SelectDesktop $target; SetDesktopHelper}
    if (!$pending -and (!$installed -or $active -cne $target -or !(RuntimeReady))) {PutText $journal (@{from=$active;to=$target}|ConvertTo-Json -Compress)}
    exit 42
} catch { exit $failure }
