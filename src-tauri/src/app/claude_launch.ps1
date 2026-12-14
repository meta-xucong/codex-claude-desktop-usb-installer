$ErrorActionPreference = 'Stop'
try {
    $env:PSModulePath = $PSHOME + '\Modules'
    if (!(Get-ExecutionPolicy -List | Where-Object ExecutionPolicy -ne Undefined)) {
        Set-ExecutionPolicy RemoteSigned -Scope Process -Force
    }
    if ($env:CAM_CLAUDE_ACTION -ceq 'stage') {
        & (Join-Path $env:CAM_CLAUDE_MEDIA 'claude-desktop-stage.ps1')
    } else {
        & (Join-Path $env:CAM_CLAUDE_MEDIA 'claude-desktop-worker.ps1')
    }
    exit $LASTEXITCODE
} catch [System.Management.Automation.PSSecurityException] {
    try {
        switch (Get-ExecutionPolicy) {
            Restricted { exit 56 }
            AllSigned { exit 57 }
            RemoteSigned { exit 58 }
        }
    } catch {}
    exit 39
} catch {
    exit 40
}
