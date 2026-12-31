$ErrorActionPreference = "Stop"
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$repo = Split-Path -Parent (Split-Path -Parent $here)
$env:PYTHONUTF8 = "1"
$env:PYTHONPATH = $here
Push-Location $here
try {
    & python -m PyInstaller --noconfirm --clean --distpath (Join-Path $here "dist") --workpath (Join-Path $here "build") (Join-Path $here "contract-kit.spec")
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    Pop-Location
}
$target = Join-Path $repo "dev-apps\contract-registry\bin"
New-Item -ItemType Directory -Force -Path $target | Out-Null
Copy-Item (Join-Path $here "dist\contract-kit.exe") $target -Force
Write-Host "Собрано: $(Join-Path $target 'contract-kit.exe')"
