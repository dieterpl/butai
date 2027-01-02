# What only a real Windows can say about the installer: it makes the shortcuts,
# the app opens, and the installer runs over a butai that is in the tray, which
# has no window to close.
#
#   scripts/desktop-smoke.ps1 dist/desktop/butai-setup-<version>.exe
param([Parameter(Mandatory)][string]$Setup)
$ErrorActionPreference = "Stop"
$app = "$env:LOCALAPPDATA\Programs\butai-desktop\butai-desktop.exe"
$desktop = Join-Path ([Environment]::GetFolderPath("Desktop")) "butai.lnk"
$menu = Join-Path ([Environment]::GetFolderPath("Programs")) "butai.lnk"
# The first start asks about remote access, in a dialog nobody here can answer.
New-Item -ItemType File -Force "$env:APPDATA\butai\remote-access-asked" | Out-Null

function Install {
  $run = Start-Process $Setup "/S" -PassThru
  if (-not $run.WaitForExit(120000)) { $run.Kill(); throw "the installer did not finish" }
  if ($run.ExitCode -ne 0) { throw "the installer ended with $($run.ExitCode)" }
}
function Running { @(Get-Process butai-desktop -ErrorAction SilentlyContinue) }
function Wait-For([string]$what, [scriptblock]$ok) {
  foreach ($i in 1..60) { if (& $ok) { return }; Start-Sleep -Milliseconds 500 }
  throw "no $what"
}

Install
foreach ($link in $desktop, $menu) {
  $target = (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath
  if ($target -ne $app) { throw "$link points to '$target'" }
}

# As Windows starts it.
Start-Process $app "--in-tray"
Wait-For "daemon" { Get-Process butai -ErrorAction SilentlyContinue }
Start-Sleep 5
if (-not (Running)) { throw "the app did not stay in the tray" }
if (Running | Where-Object MainWindowHandle -ne 0) { throw "it opened a window" }

# Started again, it is the same app, with its window.
Start-Process $app
Wait-For "window" { Running | Where-Object MainWindowTitle -eq "butai" }
(Running | Where-Object MainWindowTitle -eq "butai").CloseMainWindow() | Out-Null
Wait-For "closed window" { -not (Running | Where-Object MainWindowHandle -ne 0) }
if (-not (Running)) { throw "closing the window ended the app" }

Remove-Item $desktop
Install
if (Running) { throw "the old app still runs after the installer replaced it" }
if (-not (Test-Path $desktop)) { throw "the desktop icon was not put back" }
"the installer, its shortcuts and the tray work"
