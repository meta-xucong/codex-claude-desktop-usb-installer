# Run the standalone managers in a fresh Windows Sandbox with WebView2 installed.
param(
    [string]$InputDirectory = 'C:\Input',
    [string]$EvidenceDirectory = 'C:\Evidence'
)
$ErrorActionPreference = 'Stop'
if ($env:USERNAME -ne 'WDAGUtilityAccount') { throw 'A disposable Windows Sandbox is required' }
$id = 'io.github.wangnov.codexappmanager'
$primary = Join-Path $env:LOCALAPPDATA "$id\logs"
$fallback = Join-Path ([IO.Path]::GetTempPath()) "$id\logs"
$lock = Join-Path $env:APPDATA 'wangnov\codexappmanager\data\operation.lock'
$root = 'C:\ManagerStartupQA'
$results = Join-Path $EvidenceDirectory 'results.txt'

function Start-Case($version, $name) {
    $exe = Join-Path $root "$version\CodexAppManager.exe"
    $p = Start-Process -FilePath $exe -WorkingDirectory (Split-Path $exe) -PassThru -RedirectStandardError (Join-Path $EvidenceDirectory "$name-stderr.txt") -RedirectStandardOutput (Join-Path $EvidenceDirectory "$name-stdout.txt")
    [void]$p.Handle
    Add-Content $results "Started $name PID $($p.Id)"
    return $p
}

function Test-Window($name, $logPath) {
    $p = Start-Case 'fixed' $name
    try {
        $until = [datetime]::UtcNow.AddSeconds(100)
        do {
            Start-Sleep -Milliseconds 250
            $p.Refresh()
            if ($p.HasExited) { throw "$name exited with $($p.ExitCode)" }
            if (!$p.MainWindowHandle -or !$p.Responding) { continue }
            if (!$logPath) {
                if ($p.MainWindowTitle -in 'Codex App Manager','Codex App 管理器') { break }
            } elseif ([IO.File]::Exists($logPath)) {
                $stream = [IO.File]::Open($logPath, 'Open', 'Read', 'ReadWrite,Delete')
                $reader = [IO.StreamReader]::new($stream)
                try { $content = $reader.ReadToEnd() } finally { $reader.Dispose() }
                $start = $content.IndexOf("pid=$($p.Id), unix_ms=")
                if ($start -ge 0 -and $content.Substring($start).Contains('frontend ready lang=')) { break }
            }
        } while ([datetime]::UtcNow -lt $until)
        if ([datetime]::UtcNow -ge $until) { throw "$name did not reach the expected window/log state (last title '$($p.MainWindowTitle)')" }
        Add-Content $results "PASS $name visible and responding PID $($p.Id), title '$($p.MainWindowTitle)'"
    } finally {
        if (!$p.HasExited) { $p.Kill(); $p.WaitForExit() }
    }
}

try {
    if ((Test-Path $root) -or (Test-Path $primary) -or (Test-Path $fallback)) { throw 'Expected a fresh profile' }
    foreach ($version in 'original','fixed') {
        $dir = [IO.Directory]::CreateDirectory((Join-Path $root $version)).FullName
        Copy-Item -LiteralPath (Join-Path $InputDirectory "$version.exe") -Destination (Join-Path $dir 'CodexAppManager.exe')
    }
    [void][IO.Directory]::CreateDirectory($primary)
    $acl = Get-Acl $primary
    $denied = Get-Acl $primary
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $denied.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'Write','ContainerInherit,ObjectInherit','None','Deny'))
    Set-Acl -LiteralPath $primary -AclObject $denied
    $logName = 'codex-app-manager.log'
    $log = Join-Path $primary $logName
    try { [IO.File]::AppendAllText($log,'probe'); throw 'ACL did not deny writing' }
    catch [UnauthorizedAccessException] { Add-Content $results 'PASS real log write returned Access Denied' }

    $p = Start-Case 'original' 'baseline'
    if (!$p.WaitForExit(180000)) { throw 'Old manager did not exit as expected' }
    $stderr = Get-Content -LiteralPath (Join-Path $EvidenceDirectory 'baseline-stderr.txt') -Raw
    if ($p.ExitCode -eq 0 -or !$stderr -or $stderr -notmatch 'failed to build Codex App Manager' -or
        $stderr -notmatch 'log' -or $stderr -notmatch 'os error 5|拒绝访问|Access is denied') {
        throw "Old binary did not reproduce the expected log initialization failure (exit $($p.ExitCode))"
    }
    if (!(Test-Path -LiteralPath $lock) -or (Get-Item $lock).Length -ne 0) { throw 'Expected persistent empty operation.lock' }
    Add-Content $results "PASS original manager exited with log plugin error; empty operation.lock left in place"

    $tempLog = Join-Path $fallback $logName
    Test-Window 'protected-directory' $tempLog
    if (!([IO.File]::ReadAllText($tempLog)).Contains('default log unavailable')) { throw 'Missing fallback diagnostic' }
    Set-Acl -LiteralPath $primary -AclObject $acl
    Test-Window 'normal-directory' $log
    $held = [IO.File]::Open($log,'Open','Read','None')
    try { Test-Window 'exclusive-log-file' $tempLog } finally { $held.Dispose() }
    Set-Acl -LiteralPath $primary -AclObject $denied
    $held = [IO.File]::Open($tempLog,'Open','Read','None')
    try { Test-Window 'both-writers-unavailable' $null } finally { $held.Dispose() }
    Add-Content $results 'COMPLETE'
} catch {
    Add-Content $results ("FAIL " + $_.Exception.Message + " (line " + $_.InvocationInfo.ScriptLineNumber + ")")
    exit 1
}
