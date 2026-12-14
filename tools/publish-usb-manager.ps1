# Run on the release workstation (PowerShell 7). This script does not upload.
[CmdletBinding(DefaultParameterSetName='publish')]
param(
 [Parameter(Mandatory,ParameterSetName='init')][switch]$Initialize,
 [Parameter(Mandatory,ParameterSetName='publish')][string]$Manager,
 [Parameter(Mandatory,ParameterSetName='publish')][string[]]$Launcher,
 [Parameter(Mandatory,ParameterSetName='publish')][string[]]$Base,
 [Parameter(Mandatory,ParameterSetName='publish')][string]$Output,
 [Parameter(ParameterSetName='publish')][string]$Notes='更新 U 盘管理器'
)
$ErrorActionPreference='Stop'
$crate=Join-Path $PSScriptRoot '../crates/usb-manager-update'
$pub=Join-Path $crate 'release.pub'
$publisher=Join-Path $crate 'target/debug/examples/publish.exe'
$vault=Join-Path $env:LOCALAPPDATA 'AGENT-Release/manager-1.dpapi'
$protection=[Security.Cryptography.DataProtectionScope]::CurrentUser
function Invoke-Publisher([string[]]$Arguments){
 $si=[Diagnostics.ProcessStartInfo]::new($publisher)
 $si.UseShellExecute=$false
 $si.RedirectStandardInput=$true
 $si.RedirectStandardOutput=$true
 foreach($arg in $Arguments){$si.ArgumentList.Add($arg)}
 $p=[Diagnostics.Process]::Start($si)
 try{
  $p.StandardInput.BaseStream.Write($seed,0,32)
  $p.StandardInput.Close()
  $line=$p.StandardOutput.ReadToEnd().Trim()
  $p.WaitForExit()
  if($p.ExitCode -ne 0){throw 'Manager publisher failed'}
  return $line
 }finally{$p.Dispose()}
}
if($Initialize){
 if((Test-Path -LiteralPath $vault) -or (Get-Content -Raw -LiteralPath $pub).Trim() -ne 'uninitialized'){throw 'Release key already configured'}
 $seed=[Security.Cryptography.RandomNumberGenerator]::GetBytes(32)
 try{
  $key=Invoke-Publisher @('public')
  if([Convert]::FromBase64String($key).Length -ne 32){throw 'Invalid public key'}
  [void][IO.Directory]::CreateDirectory((Split-Path $vault))
  $out=[IO.File]::Open($vault,[IO.FileMode]::CreateNew)
  try{$out.Write([Security.Cryptography.ProtectedData]::Protect($seed,$null,$protection))}finally{$out.Dispose()}
  [IO.File]::WriteAllText($pub,$key)
 }finally{[Array]::Clear($seed,0,32)}
 return
}
$seq=[long](Get-Content -Raw -LiteralPath "$crate/sequence.txt").Trim()
$reference=$null
$anchors=@(foreach($path in $Base){
 # All release trees in an EXE-only rollout must use the same companion files.
 $fixed=@(Get-Content -LiteralPath (Join-Path $path 'SHA256SUMS.txt') | Where-Object {
    $_ -notmatch '^[0-9a-f]{64}\s+(CodexAppManager\.exe|CodexDesktopSetup\.exe|usb-manifest\.json)$'
 } | Sort-Object)
 if(!$fixed.Count){throw 'Empty base checksum list'}
 if($null -eq $reference){$reference=$fixed}
 elseif(Compare-Object $reference $fixed -CaseSensitive){throw "Companion files changed, cannot ship a manager-only update to $path"}
 $anchor=& $publisher anchor (Resolve-Path -LiteralPath $path).Path
 if($LASTEXITCODE -or $anchor -notmatch '^[0-9a-f]{64}$'){throw 'Invalid base'}
 $anchor
})
$managerItem=Get-Item -LiteralPath $Manager
if((Test-Path -LiteralPath $Output) -or !$anchors.Count -or !$Launcher.Count){throw 'Use a fresh output directory with approved bases and launchers'}
$dir=New-Item -ItemType Directory -Path $Output
$body=Join-Path $dir.FullName 'release.json'
$payload=[ordered]@{schema=1;product='agent-usb-manager';channel='stable';platform='windows-x64';sequence=$seq;minLauncher=1;component='manager';compatibleBaseAnchors=$anchors;launchers=@(foreach($f in $Launcher){(Get-FileHash -LiteralPath $f).Hash.ToLowerInvariant()});size=$managerItem.Length;sha256=(Get-FileHash -LiteralPath $Manager).Hash.ToLowerInvariant();notes=$Notes}
[IO.File]::WriteAllText($body,($payload|ConvertTo-Json -Compress))
$seed=[Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($vault),$null,$protection)
try{Invoke-Publisher @('sign',$body,$body)}finally{[Array]::Clear($seed,0,32)}
Copy-Item -LiteralPath $Manager -Destination (Join-Path $dir.FullName 'CodexAppManager.exe')
foreach($entry in $Launcher) {
 & $publisher verify $dir.FullName $entry @Base
 if($LASTEXITCODE){throw 'Signed release verification failed'}
}
