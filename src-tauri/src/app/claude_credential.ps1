# Claude Desktop credential helper. Its stdout is the vendor's private token channel.
$ErrorActionPreference = 'Stop'
try {
    $stateDir = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'CodexAppManager\claude-desktop'
    $nativePath = Join-Path $stateDir 'Get-UsbClaudeCredential.exe'
    $nativeHost = (Get-Process -Id $PID).Path -ieq $nativePath
    if (!$nativeHost -and !$PSCommandPath) { exit 1 }
    $expectedHelper = if ($nativeHost) {$nativePath} else {$PSCommandPath}
    $self = Get-CimInstance Win32_Process -Filter "ProcessId=$PID"
    $parent = Get-Process -Id $self.ParentProcessId -ErrorAction Stop
    if ($parent.StartTime -gt (Get-Process -Id $PID).StartTime -or $parent.SessionId -ne (Get-Process -Id $PID).SessionId) { exit 1 }
    $root = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'CodexUsbClaudeDesktop'
    $versions = @(if ([IO.File]::Exists((Join-Path $stateDir 'desktop-version'))) {
        [IO.File]::ReadAllText((Join-Path $stateDir 'desktop-version'))
    })
    if ([IO.File]::Exists((Join-Path $stateDir 'desktop-pending.json'))) {
        $versions += (Get-Content -LiteralPath (Join-Path $stateDir 'desktop-pending.json') -Raw | ConvertFrom-Json).to
    }
    $trusted = $false
    foreach ($v in $versions) {
        if ($v -cmatch '^\d+\.\d+\.\d+\.0$' -and $parent.Path -ieq (Join-Path $root ($v+'\app\claude.exe'))) { $trusted=$true; break }
    }
    if (!$trusted) { exit 1 }
    foreach ($path in 'HKLM:\SOFTWARE\Policies\Claude','HKCU:\SOFTWARE\Policies\Claude') {
        if (Test-Path -LiteralPath $path -ErrorAction Stop) {
            $policy = Get-Item -LiteralPath $path -ErrorAction Stop
            if (@($policy.GetValueNames() -match '^(inference|bootstrap|deploymentMode)').Count) { exit 1 }
        }
    }
    $library = Join-Path $env:LOCALAPPDATA 'Claude-3p\configLibrary'
    $id = '00000000-0000-4000-8000-000000157210'
    $meta = Get-Content -LiteralPath (Join-Path $library '_meta.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    $profile = Get-Content -LiteralPath (Join-Path $library ($id + '.json')) -Raw -Encoding UTF8 | ConvertFrom-Json
    $endpoint = [string]$profile.inferenceGatewayBaseUrl
    $localModels = $endpoint -cmatch '^http://127\.0\.0\.1:[1-9][0-9]{3,4}$'
    if ($meta.appliedId -cne $id -or (!$localModels -and $endpoint -cne 'https://404token.xyz') -or
        $profile.inferenceProvider -cne 'gateway' -or $profile.inferenceCredentialHelper -ine $expectedHelper -or $profile.inferenceGatewayApiKey) { exit 1 }
    $record = Get-Content -LiteralPath (Join-Path $stateDir 'connection.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($record.pipe -notmatch '^CodexUsbDirect-[0-9]+-[0-9a-f]{32}$') { exit 1 }
    $client = [IO.Pipes.NamedPipeClientStream]::new('.', $record.pipe, [IO.Pipes.PipeDirection]::InOut,
        [IO.Pipes.PipeOptions]::None, [Security.Principal.TokenImpersonationLevel]::Identification)
    try {
        $client.Connect(3000)
        $verb = if ($localModels) {'--claude-model-connection'; $endpoint} else {'--claude-account-status'}
        $request = @{schemaVersion=1;requestId=[guid]::NewGuid().ToString('N');args=@($verb)}
        $bytes = [Text.Encoding]::UTF8.GetBytes(($request | ConvertTo-Json -Compress))
        $writer = [IO.BinaryWriter]::new($client)
        $writer.Write([int]$bytes.Length); $writer.Write($bytes); $writer.Flush()
        $reader = [IO.BinaryReader]::new($client)
        $length = $reader.ReadInt32()
        if ($length -lt 1 -or $length -gt 65536) { exit 1 }
        $response = [Text.Encoding]::UTF8.GetString($reader.ReadBytes($length)) | ConvertFrom-Json
        if ($response.ok -ne $true) { exit 1 }
        if ($localModels) {
            $fields = @($response.message -split '\|', 2)
            if ($fields.Count -ne 2 -or $fields[0] -cne $record.identity -or $fields[1] -cnotmatch '^[0-9a-f]{32}$') { exit 1 }
            if ($nativeHost) { return (@{token=$fields[1]} | ConvertTo-Json -Compress) }
            [Console]::Out.Write($fields[1])
            exit 0
        }
        if ($response.message -cne $record.identity) { exit 1 }
    } finally { $client.Dispose() }
    $secure = ConvertTo-SecureString $record.credential
    $pointer = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
    try {
        $token = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($pointer)
    }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($pointer); $secure.Dispose() }
    if ([string]::IsNullOrWhiteSpace($token)) { exit 1 }
    if ($nativeHost) { return (@{token=$token} | ConvertTo-Json -Compress) }
    [Console]::Out.Write($token)
    exit 0
} catch { exit 1 }
