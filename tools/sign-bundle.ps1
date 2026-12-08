param(
    [Parameter(Mandatory = $true)]
    [string]$Path
)

$ErrorActionPreference = "Stop"

# The engine hash is pinned in tools/engine.lock.json before the bundle is
# signed. Authenticode rewrites the PE certificate table and changes SHA-256,
# so signing the engine here would invalidate the runtime integrity check.
if ([System.IO.Path]::GetFileName($Path) -ieq "opencode.exe") {
    Write-Host "skipping Authenticode for engine: $Path"
    exit 0
}

$thumbprint = $env:ECO_SIGN_THUMBPRINT
if (-not $thumbprint) {
    throw "ECO_SIGN_THUMBPRINT is not set"
}

$cert = Get-ChildItem Cert:\CurrentUser\My |
    Where-Object { $_.Thumbprint -eq $thumbprint -and $_.HasPrivateKey }
if (-not $cert) {
    throw "code-signing certificate $thumbprint not found in CurrentUser\My"
}

$result = Set-AuthenticodeSignature -FilePath $Path -Certificate $cert -HashAlgorithm SHA256
if (-not $result.SignerCertificate) {
    throw "cannot sign ${Path}: $($result.StatusMessage)"
}
Write-Host "signed: $Path"
