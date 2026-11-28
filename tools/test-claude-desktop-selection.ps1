# Run on Windows. Only the native window and Code start are simulated.
$ErrorActionPreference='Stop'
$source=Join-Path $PSScriptRoot '..\src-tauri\src\app\claude_desktop.ps1'
$root=Join-Path ([IO.Path]::GetTempPath()) ('claude-selection-test-'+[guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($root)
try {
    & {
        $ast=[Management.Automation.Language.Parser]::ParseFile($source,[ref]$null,[ref]$null)
        $fn=$ast.EndBlock.Statements | Where-Object Name -eq 'OtherDesktopRunning'
        . ([scriptblock]::Create($fn.Extent.Text))
        $machineRoot='C:\fixture\ClaudeDesktop'
        $current=$machineRoot+'\6.28899.6.0\app\claude.exe'
        $other=$machineRoot+'\6.28899.2.0\app\claude.exe'
        $cli=$env:LOCALAPPDATA+'\Claude-3p\claude-code\claude.exe'
        $session=[Diagnostics.Process]::GetCurrentProcess().SessionId
        $count=@{scans=0}
        function Get-Process($name) {
            if ($name -ne 'Claude') {throw 'Unexpected process lookup'}
            $count.scans++
            foreach($path in $images) { [pscustomobject]@{SessionId=$session;Path=$path} }
            [pscustomobject]@{SessionId=$session+1;Path=$current}
        }
        foreach($case in @(
            @{images=@();blocked=$false},@{images=@($cli);blocked=$false},
            @{images=@($other);blocked=$true},@{images=@($other,$current);blocked=$false},
            @{images=@($current,$other);blocked=$false},@{images=@($current);blocked=$false}
        )){
            $images=$case.images;$count.scans=0
            if ((OtherDesktopRunning $current) -ne $case.blocked -or $count.scans -ne 1) {throw 'Open process selection regression'}
        }
        if (!(OtherDesktopRunning)) {throw 'Update must still detect the running desktop'}
        Write-Output 'Open process enumeration: six cases passed, one scan per open decision'
    }
    $script=@'
param($source,$root,$fail)
$ErrorActionPreference='Stop'
$ast=[Management.Automation.Language.Parser]::ParseFile($source,[ref]$null,[ref]$null)
foreach($f in $ast.FindAll({param($n)$n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -in 'CompleteSelection','PutText','SyncForDesktop','SetDesktopHelper','ReadJson','TestPickerTarget'},$false)){
    . ([scriptblock]::Create($f.Extent.Text))
}
$selection=Join-Path $root 'desktop-version'
$journal=Join-Path $root 'desktop-pending.json'
$helper=Join-Path $root 'script.ps1'
$nativeHelper=Join-Path $root 'native.exe'
$profilePath=Join-Path $root 'profile.json'
$env:CAM_CLAUDE_PICKER_PAIRS=[IO.File]::ReadAllText((Join-Path (Split-Path $source) 'claude_picker_pairs.json'))
$record=Join-Path $root 'record.json'
[IO.File]::WriteAllText($nativeHelper,'fixture')
PutText $record '{"credentialHostVersion":2}'
$rows=@('claude-opus-5-5')
if ($fail -ne 'unqualified-native') {$rows+='local-extra/claude-sonnet-5-5'}
PutText $profilePath (@{inferenceCredentialHelper=$nativeHelper;inferenceModels=$rows;personal='keep'}|ConvertTo-Json)
function SelectDesktop($version){$script:exe=$version; $script:classic=$version -ceq '1.4758.0.0'; $script:selectedPair=$version+'/'+$(if($fail -like 'unqualified*'){'2.1.331'}else{'2.1.330'})}
function FindClassicGit {'fixture'}
function EnsureGit {}
function InstallClassicRuntime {}
function OtherDesktopRunning {return $false}
function RuntimeReady {return $true}
function WaitForDesktop($path,[switch]$seed){if($fail -eq 'fail'){throw 'Fixture: new Code did not start'}}
function SyncShared($kind){[IO.File]::WriteAllText((Join-Path $root 'shared'),$script:exe)}
$item=@{from='1.4758.0.0';to='6.28899.6.0'}
PutText $selection $item.from
PutText $journal ($item|ConvertTo-Json -Compress)
CompleteSelection $item
'@
    $case=Join-Path $root 'case.ps1'
    [IO.File]::WriteAllText($case,$script)
    foreach($mode in 'fail','unqualified','unqualified-native','success'){
        & powershell.exe -NoProfile -NonInteractive -File $case $source $root $mode
        $code=$LASTEXITCODE
        $want=if($mode -eq 'success'){'6.28899.6.0'}else{'1.4758.0.0'}
        $profile=Get-Content -Raw -LiteralPath (Join-Path $root 'profile.json') | ConvertFrom-Json
        $expectedHelper=Join-Path $root $(if($mode -eq 'success'){'script.ps1'}else{'native.exe'})
        $expectedModels=if ($mode -eq 'unqualified-native') {'claude-opus-5-5'} else {'claude-opus-5-5|local-extra/claude-sonnet-5-5'}
        if ($profile.inferenceCredentialHelper -ne $expectedHelper -or ($profile.inferenceModels -join '|') -cne $expectedModels -or $profile.personal -ne 'keep') {throw "Unexpected settings after $mode"}
        if($code -ne $(if($mode -eq 'success'){0}elseif($mode -like 'unqualified*'){53}else{35}) -or
           [IO.File]::ReadAllText((Join-Path $root 'desktop-version')) -cne $want -or
           ($mode -notlike 'unqualified*' -and [IO.File]::ReadAllText((Join-Path $root 'shared')) -cne $want) -or
           [IO.File]::Exists((Join-Path $root 'desktop-pending.json'))){throw "Failed selection case $mode ($code)"}
        Write-Output "$mode restored/selected $want"
    }
}finally{
    foreach($name in 'case.ps1','desktop-version','shared','desktop-pending.json','profile.json','record.json','native.exe'){[IO.File]::Delete((Join-Path $root $name))}
    [IO.Directory]::Delete($root)
}
