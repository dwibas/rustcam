# RustCam build script — produces a self-contained `dist/` folder.
#
#   pwsh -File scripts\build.ps1            # release build + dist/
#   pwsh -File scripts\build.ps1 -Debug     # debug build
#
# Output: dist\rustcam.exe + dist\rustcam_vcam.dll (+ register helper notes).

param(
    [switch]$Debug
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $root 'target'
}

$profile = if ($Debug) { 'debug' } else { 'release' }
$cargoArgs = @('build', '-p', 'rustcam', '-p', 'rustcam-vcam')
if (-not $Debug) { $cargoArgs += '--release' }

Write-Host "==> cargo $($cargoArgs -join ' ')" -ForegroundColor Cyan
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$out = Join-Path $env:CARGO_TARGET_DIR $profile
$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force -Path $dist | Out-Null

$exe = Join-Path $out 'rustcam.exe'
$dll = Join-Path $out 'rustcam_vcam.dll'
foreach ($f in @($exe, $dll)) {
    if (-not (Test-Path $f)) { throw "missing build artifact: $f" }
    Copy-Item $f (Join-Path $dist (Split-Path -Leaf $f)) -Force
}

Write-Host ""
Write-Host "dist/:" -ForegroundColor Cyan
Get-ChildItem $dist | Select-Object Name, @{n='MB';e={[math]::Round($_.Length/1MB,2)}} | Format-Table -AutoSize | Out-String | Write-Host
Write-Host "Next steps:" -ForegroundColor Green
Write-Host "  dist\rustcam.exe --register-vcam   # install the virtual camera (per-user, no admin)"
Write-Host "  dist\rustcam.exe                   # run the app"
