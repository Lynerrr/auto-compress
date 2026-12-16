# auto-compress installer for Windows, run in PowerShell:
#   irm https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.ps1 | iex
# uninstall:
#   $env:AC_UNINSTALL=1; irm https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.ps1 | iex
& {
$ErrorActionPreference = 'Stop'
$Repo   = 'Lynerrr/auto-compress'
$Dir    = "$env:LOCALAPPDATA\auto-compress"
$Bin    = "$Dir\auto-compress.exe"
$CfgDir = "$env:USERPROFILE\.config\auto-compress"   # same layout the binary uses on every OS
$Cfg    = "$CfgDir\config.json"
$State  = "$env:USERPROFILE\.local\state\auto-compress"
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$Port   = 8787

function say($m)  { Write-Host ":: $m" -ForegroundColor Magenta }
function ok($m)   { Write-Host "  + $m" -ForegroundColor Green }
function warn($m) { Write-Host "  ! $m" -ForegroundColor Yellow }
# throw, not exit: exit would close the user's terminal under `iex`
function die($m)  { Write-Host "  x $m" -ForegroundColor Red; throw $m }
function refresh-path { $env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [Environment]::GetEnvironmentVariable('Path', 'User') }
function stop-running {
  Stop-Process -Name auto-compress -Force -ErrorAction SilentlyContinue
  # its ffmpeg outlives it on Windows (maybe suspended); only ours writes *.ac-part.mp4
  Get-CimInstance Win32_Process -Filter "Name='ffmpeg.exe'" | Where-Object { $_.CommandLine -like '*.ac-part.mp4*' } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

if ($env:AC_UNINSTALL) {
  Remove-Item Env:AC_UNINSTALL
  say 'Uninstalling auto-compress'
  stop-running
  Remove-ItemProperty $RunKey -Name auto-compress -ErrorAction SilentlyContinue
  Remove-Item $Dir -Recurse -Force -ErrorAction SilentlyContinue
  ok 'program and autostart removed'
  if ((Read-Host '  Also delete settings and history? [y/N]') -match '^[Yy]') {
    Remove-Item $CfgDir, $State -Recurse -Force -ErrorAction SilentlyContinue; ok 'settings removed'
  }
  Write-Host '  Already-compressed videos are kept, of course.'
  return
}

Write-Host "`n  AUTO-COMPRESS  shrinks your replays in the background`n" -ForegroundColor Magenta

# ---------- requirements ----------
say 'Checking requirements'
if (-not [Environment]::Is64BitOperatingSystem) { die '64-bit Windows only' }
if (-not (Get-Command ffmpeg -ErrorAction SilentlyContinue)) {
  if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
    die 'ffmpeg is missing and so is winget: install ffmpeg (https://www.gyan.dev/ffmpeg/builds/), add it to PATH, rerun'
  }
  say 'ffmpeg not found, installing it with winget'
  winget install --id Gyan.FFmpeg -e --source winget --accept-source-agreements --accept-package-agreements
  refresh-path
  if (-not (Get-Command ffmpeg -ErrorAction SilentlyContinue)) { die 'ffmpeg still not on PATH: open a new terminal and rerun' }
}
if (-not (Get-Command ffprobe -ErrorAction SilentlyContinue)) { die 'ffprobe missing next to ffmpeg: install a full build (winget install Gyan.FFmpeg)' }
ok "ffmpeg ($((Get-Command ffmpeg).Source))"
$encs = ffmpeg -hide_banner -encoders 2>$null | Out-String
$encoder = 'libsvtav1'
if ($encs -match 'libsvtav1') { ok 'SVT-AV1 encoder' }
elseif ($encs -match 'libx265') { $encoder = 'libx265'; warn 'no SVT-AV1 in your ffmpeg, using x265 (HEVC) instead. Files will be ~30% bigger' }
else { die 'your ffmpeg has neither libsvtav1 nor libx265: winget install Gyan.FFmpeg' }

# ---------- binary ----------
if (Test-Path $Bin) { say 'Updating the installed program' } else { say 'Installing program' }
New-Item -ItemType Directory -Force $Dir | Out-Null
stop-running
Get-Process auto-compress -ErrorAction SilentlyContinue | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue # exe stays locked until it exits
$ProgressPreference = 'SilentlyContinue' # Invoke-WebRequest's progress bar makes it crawl on PS 5
Invoke-WebRequest "https://github.com/$Repo/releases/latest/download/auto-compress-x86_64-windows.exe" -OutFile "$Bin.tmp" -UseBasicParsing
Move-Item "$Bin.tmp" $Bin -Force
ok $Bin

# ---------- settings ----------
if (Test-Path $Cfg) {
  say "Keeping your existing settings ($Cfg)"
} else {
  say 'Where do your replays get saved?'
  $found = @()
  # OBS: the replay buffer saves into the recording folder of each profile
  Get-ChildItem "$env:APPDATA\obs-studio\basic\profiles\*\basic.ini" -ErrorAction SilentlyContinue | ForEach-Object {
    Select-String -Path $_.FullName -Pattern '^(RecFilePath|FilePath)=(.+)$' | ForEach-Object { $found += $_.Matches[0].Groups[2].Value.TrimEnd('/', '\') }
  }
  $found = @($found | Where-Object { Test-Path $_ } | Select-Object -Unique)
  if (-not $found) { $found = @([Environment]::GetFolderPath('MyVideos')) }
  Write-Host "  Found: $($found -join ';')" -ForegroundColor Cyan
  $ans = Read-Host "  Press Enter to use these, or type folders separated by ';'"
  $dirs = if ($ans) { @($ans -split ';' | ForEach-Object { $_.Trim().TrimEnd('/', '\') } | Where-Object { $_ }) } else { $found }
  if (-not $dirs) { die 'no folders given' }
  foreach ($d in $dirs) { if (Test-Path $d) { ok $d } else { warn "$d doesn't exist (yet)" } }

  $prefix = Read-Host '  Only touch files starting with [Replay] (* = every .mp4)'
  if (-not $prefix) { $prefix = 'Replay' }
  $recursive = (Read-Host '  Also look inside subfolders (e.g. one folder per game)? [y/N]') -match '^[Yy]'

  Write-Host "`n  It compresses $(if ($prefix -eq '*') { 'ALL *.mp4' } else { "$prefix*.mp4" }) files and REPLACES THE ORIGINALS once the copy is verified."
  $start = (Read-Host '  Start compressing right away? (otherwise press START in the web UI) [y/N]') -match '^[Yy]'

  $c = [ordered]@{ dirs = @($dirs); prefix = $prefix; recursive = $recursive; encoder = $encoder; paused = -not $start; port = $Port }
  if ($encoder -eq 'libx265') { $c.quality = 24; $c.preset = 'medium' }
  New-Item -ItemType Directory -Force $CfgDir | Out-Null
  [IO.File]::WriteAllText($Cfg, ($c | ConvertTo-Json)) # no BOM: serde_json rejects one, Set-Content on PS 5 writes it
  ok 'settings saved (everything else is editable in the web UI)'
}

# ---------- autostart ----------
say 'Setting up autostart'
Set-ItemProperty $RunKey -Name auto-compress -Value "`"$Bin`""
refresh-path # so it sees a freshly installed ffmpeg
Start-Process $Bin -WorkingDirectory $Dir
Start-Sleep 2
if (-not (Get-Process auto-compress -ErrorAction SilentlyContinue)) { die "it exited right away: is port $Port taken? Try running $Bin" }
ok 'running, starts automatically when you log in'

$p = (Get-Content $Cfg -Raw | ConvertFrom-Json).port
Write-Host "`n  Open http://127.0.0.1:$p to watch it work and change settings.`n" -ForegroundColor Magenta
}
