# End-to-end verification for RustCam — no phone required.
#
#   pwsh -File scripts\verify.ps1            # full run
#   pwsh -File scripts\verify.ps1 -SkipVcam  # skip DirectShow/ffmpeg part
#
# Steps:
#   1. build mock-phone, probe, shm-source, rustcam-vcam
#   2. start mock-phone on a private port
#   3. run probe: handshake + >=100 decoded frames + sane fps/bitrate
#   4. publish a test pattern into shared memory, register the virtual camera,
#      capture 60 frames with ffmpeg/ffprobe, assert the device streamed
#   5. clean up every background process
#
# Exit code 0 = all checks passed.

param(
    [int]$Port = 4747,
    [int]$Frames = 180,
    [switch]$SkipVcam
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $root 'target' }
$out = Join-Path $env:CARGO_TARGET_DIR 'release'
$failures = @()
$background = @()

function Fail([string]$msg) {
    $script:failures += $msg
    Write-Host "FAIL  $msg" -ForegroundColor Red
}
function Pass([string]$msg) { Write-Host "ok    $msg" -ForegroundColor Green }
function Note([string]$msg) { Write-Host "      $msg" -ForegroundColor DarkGray }

function Wait-Port([int]$p, [int]$timeoutSec = 10) {
    $deadline = (Get-Date).AddSeconds($timeoutSec)
    while ((Get-Date) -lt $deadline) {
        try {
            $c = New-Object System.Net.Sockets.TcpClient
            $c.Connect('127.0.0.1', $p)
            $c.Close()
            return $true
        } catch { Start-Sleep -Milliseconds 150 }
    }
    return $false
}

try {
    Write-Host "==> building tools (release)" -ForegroundColor Cyan
    & cargo build --release -p mock-phone -p probe -p shm-source -p rustcam -p rustcam-vcam 2>&1 |
        Where-Object { $_ -match 'error|warning' } | ForEach-Object { Write-Host $_ }
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

    # ---------------------------------------------------------------- probe --
    Write-Host "==> mock phone + probe" -ForegroundColor Cyan
    $mp = Start-Process -FilePath (Join-Path $out 'mock-phone.exe') `
        -ArgumentList @('--port', "$Port", '--fps', '30') -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $env:CARGO_TARGET_DIR 'mock-phone.log')
    $background += $mp
    if (-not (Wait-Port $Port 10)) { throw "mock-phone did not open port $Port" }

    $probeOut = & (Join-Path $out 'probe.exe') --host 127.0.0.1 --port $Port --frames $Frames 2>&1
    $probeText = ($probeOut | Out-String)
    Write-Host $probeText
    if ($probeText -match 'frames\s*:\s*(\d+)') {
        $got = [int]$Matches[1]
        if ($got -ge [math]::Min(100, $Frames - 20)) { Pass "probe decoded $got frames" }
        else { Fail "probe decoded only $got frames" }
    } else { Fail "probe output did not report a frame count" }
    if ($probeText -match '(\d{3,4})\s*x\s*(\d{3,4})') { Pass "resolution $($Matches[1])x$($Matches[2])" }
    if ($probeText -match 'fps[^\d]*(\d+(?:\.\d+)?)') {
        $fps = [double]$Matches[1]
        if ($fps -ge 20) { Pass "fps $fps" } else { Fail "fps too low: $fps" }
    }
    if ($probeText -match 'bitrate:\s*(\d+(?:\.\d+)?)\s*Mbit/s') {
        $mbit = [double]$Matches[1]
        if ($mbit -ge 1) { Pass "bitrate $mbit Mbit/s" } else { Fail "bitrate too low: $mbit Mbit/s" }
    } else {
        Fail "probe output did not report a bitrate"
    }

    if (-not $SkipVcam) {
        # ------------------------------------------------------------ vcam --
        Write-Host "==> shared memory producer + DirectShow virtual camera" -ForegroundColor Cyan
        # The app owns the canonical registration path (HKCU, no elevation).
        # Prefer the shipped dist\ pair so the machine is left pointing at the
        # deliverable, not at a temporary build directory.
        $distApp = Join-Path (Split-Path -Parent $PSScriptRoot) 'dist\rustcam.exe'
        $appExe = if (Test-Path $distApp) { $distApp } else { Join-Path $out 'rustcam.exe' }
        if (Test-Path $appExe) {
            & $appExe --register-vcam | Out-Null
            if ($LASTEXITCODE -eq 0) {
                Note "virtual camera registered per-user via $appExe --register-vcam"
            } else {
                Fail "rustcam.exe --register-vcam returned $LASTEXITCODE"
            }
        } else {
            Note "rustcam.exe not found; assuming the camera is already registered"
        }

        $src = Start-Process -FilePath (Join-Path $out 'shm-source.exe') `
            -ArgumentList @('--width', '1280', '--height', '720', '--fps', '30') `
            -PassThru -NoNewWindow `
            -RedirectStandardOutput (Join-Path $env:CARGO_TARGET_DIR 'shm-source.log')
        $background += $src
        Start-Sleep -Milliseconds 800

        $avi = Join-Path $env:CARGO_TARGET_DIR 'vcam_test.avi'
        Remove-Item $avi -ErrorAction SilentlyContinue
        & ffmpeg -hide_banner -loglevel error -f dshow -i 'video=RustCam Virtual Camera' `
            -frames:v 60 -y $avi 2>&1 | ForEach-Object { Write-Host $_ }
        if (Test-Path $avi) {
            $probe = & ffprobe -v error -select_streams v:0 -count_frames `
                -show_entries stream=width,height,nb_read_frames `
                -of default=nw=1 $avi 2>&1 | Out-String
            Write-Host $probe
            $w = if ($probe -match 'width=(\d+)') { [int]$Matches[1] } else { 0 }
            $h = if ($probe -match 'height=(\d+)') { [int]$Matches[1] } else { 0 }
            $n = if ($probe -match 'nb_read_frames=(\d+)') { [int]$Matches[1] } else { 0 }
            if ($n -ge 30) { Pass "ffmpeg captured $n frames ($w x $h)" } else { Fail "ffmpeg captured only $n frames" }
            if ($w -eq 1280 -and $h -eq 720) { Pass "negotiated 1280x720" } else { Fail "unexpected size ${w}x${h}" }

            # A frozen device would still produce a file with the right frame
            # count, so prove the content actually moves.
            $f0 = Join-Path $env:CARGO_TARGET_DIR 'vcam_live_0.png'
            $f1 = Join-Path $env:CARGO_TARGET_DIR 'vcam_live_45.png'
            & ffmpeg -hide_banner -loglevel error -i $avi -vf "select=eq(n\,0)" -frames:v 1 -y $f0 2>&1 | Out-Null
            & ffmpeg -hide_banner -loglevel error -i $avi -vf "select=eq(n\,45)" -frames:v 1 -y $f1 2>&1 | Out-Null
            if ((Test-Path $f0) -and (Test-Path $f1)) {
                if ((Get-FileHash $f0).Hash -ne (Get-FileHash $f1).Hash) {
                    Pass "captured frames are live (frame 0 != frame 45)"
                } else {
                    Fail "captured frames are identical - the virtual camera is serving a frozen image"
                }
            } else {
                Fail "could not extract frames for the liveness check"
            }
        } else {
            Fail "ffmpeg produced no output - is the virtual camera visible? (ffmpeg -list_devices true -f dshow -i dummy)"
        }
    }
}
catch {
    Fail $_.Exception.Message
}
finally {
    foreach ($p in $background) {
        try { if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force } } catch {}
    }
}

Write-Host ""
if ($failures.Count -eq 0) {
    Write-Host "ALL CHECKS PASSED" -ForegroundColor Green
    exit 0
}
Write-Host "$($failures.Count) CHECK(S) FAILED" -ForegroundColor Red
$failures | ForEach-Object { Write-Host " - $_" -ForegroundColor Red }
exit 1
