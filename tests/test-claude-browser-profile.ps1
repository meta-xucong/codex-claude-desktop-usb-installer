$ErrorActionPreference = 'Stop'
$worker = Join-Path $PSScriptRoot '..\src-tauri\src\app\claude_desktop.ps1'
$errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($worker, [ref]$null, [ref]$errors)
if ($errors) { throw $errors[0] }
foreach ($name in 'ReadJson','PutText','SetMissingBrowserDefault','SyncShared','ConfigureDesktopProvider','ProfileReady','SelectedProfileMatches') {
    $fn = $ast.Find({param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $name}, $false)
    . ([scriptblock]::Create($fn.Extent.Text))
}
function Assert($condition, $label) {
    if (!$condition) { throw $label }
    Write-Output "PASS $label"
}

# Use only a fresh fixture tree; the fake exporter rewrites its test profile the way
# a provider rebind does. The production worker then restores the previous preferences.
$root = [IO.Directory]::CreateDirectory((Join-Path ([IO.Path]::GetTempPath()) ('claude-browser-'+[guid]::NewGuid()))).FullName
$desktopLocal = Join-Path $root 'usb'
$library = Join-Path $desktopLocal 'Claude-3p\configLibrary'
$profileId = '00000000-0000-4000-8000-000000157210'
$profilePath = Join-Path $library ($profileId+'.json')
$metaPath = Join-Path $library '_meta.json'
$record = Join-Path $root 'connection.json'
$helper = Join-Path $root 'Get-UsbClaudeCredential.ps1'
$nativeHelper = Join-Path $root 'Get-UsbClaudeCredential.exe'
$oldSwitch = $env:CAM_CLAUDE_SWITCH
$oldCodeHome = $env:CAM_CLAUDE_CODEX_HOME
try {
    [void][IO.Directory]::CreateDirectory($library)
    foreach ($dir in 'Claude','Claude-3p') {
        $d = [IO.Directory]::CreateDirectory((Join-Path $desktopLocal $dir))
        PutText (Join-Path $d.FullName 'claude_desktop_config.json') '{"deploymentMode":"3p"}'
    }
    PutText $metaPath (@{appliedId=$profileId} | ConvertTo-Json)
    $original = [ordered]@{inferenceProvider='gateway';inferenceGatewayBaseUrl='https://404token.xyz';inferenceCredentialHelper=$helper;
        inferenceModels=@('claude-sonnet-5-5',@{name='local-extra/claude-opus-5-5';labelOverride='Gemini'});modelDiscoveryEnabled=$false;
        builtinBrowserDefaultDomainPolicy='block';builtinBrowserAllowedDomains=@('docs.example.org');
        builtinBrowserBlockedDomains=@('blocked.example.org');coworkEgressAllowedHosts=@('docs.example.org');otherPreference='unchanged'}
    $originalJson = $original | ConvertTo-Json -Compress -Depth 16
    PutText $profilePath $originalJson
    SetMissingBrowserDefault
    $merged = ReadJson $profilePath
    Assert ($merged.builtinBrowserEnabled -is [bool] -and $merged.builtinBrowserEnabled) 'missing browser key gets boolean true'
    $merged.PSObject.Properties.Remove('builtinBrowserEnabled')
    Assert (($merged | ConvertTo-Json -Compress -Depth 16) -ceq $originalJson) 'only the missing field changes'

    foreach ($explicit in $false,$true) {
        $original.builtinBrowserEnabled = $explicit
        PutText $profilePath ($original | ConvertTo-Json -Depth 16)
        [IO.File]::SetLastWriteTimeUtc($profilePath, [datetime]::UtcNow.AddDays(-2))
        $before = [IO.File]::GetLastWriteTimeUtc($profilePath)
        SetMissingBrowserDefault
        Assert ((ReadJson $profilePath).builtinBrowserEnabled -eq $explicit -and
            [IO.File]::GetLastWriteTimeUtc($profilePath) -eq $before) "explicit $explicit is preserved without rewriting"
    }
    $original.builtinBrowserEnabled = $false
    PutText $profilePath ($original | ConvertTo-Json -Depth 16)
    $env:CAM_CLAUDE_SWITCH = Join-Path $root 'export-fixture.exe'
    $minimal = @{inferenceProvider='gateway';inferenceGatewayBaseUrl='https://404token.xyz';inferenceCredentialHelper=$helper} | ConvertTo-Json -Compress
    PutText (Join-Path $desktopLocal 'export.json') $minimal
    Add-Type -OutputType ConsoleApplication -OutputAssembly $env:CAM_CLAUDE_SWITCH -TypeDefinition @'
using System;
using System.IO;
class ExportFixture {
    static void Main(string[] args) {
        if (args[0] != "--usb-prepare-claude-desktop") return;
        string root = Environment.GetEnvironmentVariable("LOCALAPPDATA");
        File.Copy(Path.Combine(root, "export.json"), Path.Combine(root, @"Claude-3p\configLibrary\00000000-0000-4000-8000-000000157210.json"), true);
    }
}
'@
    $connection='fixture'
    ConfigureDesktopProvider
    SetMissingBrowserDefault
    $rebound = ReadJson $profilePath
    foreach ($field in 'builtinBrowserEnabled','builtinBrowserDefaultDomainPolicy','builtinBrowserAllowedDomains','builtinBrowserBlockedDomains','coworkEgressAllowedHosts','inferenceModels','modelDiscoveryEnabled') {
        Assert ((ConvertTo-Json -InputObject $rebound.$field -Compress -Depth 16) -ceq
                (ConvertTo-Json -InputObject $original.$field -Compress -Depth 16)) "provider rebind preserves $field"
    }
    $env:CAM_CLAUDE_CODEX_HOME = $root
    $runtime = $base = $root
    $sharedReady = Join-Path $root 'shared-ready'
    $scripts = [IO.Directory]::CreateDirectory((Join-Path $root 'codex-agent-kit\runtime\python-env\Scripts'))
    [IO.File]::Copy($env:CAM_CLAUDE_SWITCH, (Join-Path $scripts.FullName 'python.exe'))
    PutText $profilePath $originalJson
    SyncShared 'connections'
    Assert ([IO.File]::ReadAllText($profilePath) -ceq $originalJson) 'ordinary connection sync leaves the profile untouched'
    SyncShared 'capabilities'
    Assert ((ReadJson $profilePath).builtinBrowserEnabled -eq $true) 'component repair fills an absent switch'
    PutText $profilePath ($original | ConvertTo-Json -Depth 16)
    SyncShared 'capabilities'
    Assert ((ReadJson $profilePath).builtinBrowserEnabled -eq $false) 'component repair keeps explicit false'
} finally {
    $env:CAM_CLAUDE_SWITCH = $oldSwitch
    $env:CAM_CLAUDE_CODEX_HOME = $oldCodeHome
    if ([IO.Path]::GetDirectoryName($root) -eq [IO.Path]::GetTempPath().TrimEnd('\') -and
        [IO.Path]::GetFileName($root) -match '^claude-browser-[0-9a-f-]{36}$') {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
