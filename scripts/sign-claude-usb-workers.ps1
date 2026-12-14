[CmdletBinding()]
param(
    [Parameter(Mandatory)][System.Security.Cryptography.X509Certificates.X509Certificate2]$Certificate,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [string]$TimestampServer
)

$ErrorActionPreference = 'Stop'
$source = Join-Path $PSScriptRoot '../src-tauri/src/app'
$workers = [ordered]@{
    'claude-desktop-worker.ps1' = 'claude_desktop.ps1'
    'claude-desktop-stage.ps1' = 'claude_stage_desktop.ps1'
}
$options = @{Certificate=$Certificate; HashAlgorithm='SHA256'}
if ($TimestampServer) { $options.TimestampServer = $TimestampServer }

# A new directory keeps an unsuccessful signing run separate from any prior release.
$output = New-Item -ItemType Directory -Path $OutputDirectory -ErrorAction Stop
try {
    foreach ($name in $workers.Keys) {
        $path = Join-Path $output.FullName $name
        $body = [IO.File]::ReadAllText((Join-Path $source $workers[$name])).Replace("`r`n", "`n")
        [IO.File]::WriteAllText($path, $body, [Text.UTF8Encoding]::new($true))
        $result = Set-AuthenticodeSignature -LiteralPath $path @options
        if ($result.Status -ne 'Valid') { throw "Signature failed for $name ($($result.Status))." }
    }
} catch {
    foreach ($name in $workers.Keys) { [IO.File]::Delete((Join-Path $output.FullName $name)) }
    [IO.Directory]::Delete($output.FullName)
    throw
}
$output.FullName
