# Installs the NSIS setup silently, launches the installed app, checks that its
# embedded API answers, then uninstalls silently. Run on the Windows runner.
# The app in Go by default; -Rust for the one in Rust.
param([switch]$Rust)
$ErrorActionPreference = 'Stop'
if ($Rust) {
  $product = 'NATS Explorer Rust'; $listed = $product; $filter = 'nats-explorer-rust-*-setup.exe'
} else {
  $product = 'NATS Explorer'; $listed = 'NATS ExplorerNATS Explorer'; $filter = 'nats-explorer-desktop-*-setup.exe'
}
$setup = Get-ChildItem dist/desktop -Filter $filter | Select-Object -First 1
if (-not $setup) { throw 'no installer found in dist/desktop' }
$target = Join-Path $env:LOCALAPPDATA "Programs\$product"
Write-Host "Installing $($setup.FullName) to $target"
# NSIS: /D= must be the last argument and must not be quoted, so pass one raw string.
$p = Start-Process -FilePath $setup.FullName -ArgumentList "/S /D=$target" -Wait -PassThru
if ($p.ExitCode -ne 0) { throw "installer exit code $($p.ExitCode)" }
if (-not (Test-Path $target)) { throw "install directory missing: $target" }
Write-Host "Installed files:"; Get-ChildItem $target | ForEach-Object { Write-Host "  $($_.Name)" }
# Wails names the installed binary after the product ("NATS Explorer.exe").
$exeItem = Get-ChildItem $target -Filter '*.exe' | Where-Object { $_.Name -notlike 'uninstall*' } | Select-Object -First 1
if (-not $exeItem) { throw "no application binary found in $target" }
$exe = $exeItem.FullName
$uninst = Get-ChildItem $target -Filter 'uninstall*.exe' | Select-Object -First 1
if (-not $uninst) { throw 'uninstaller missing' }
# A per-user install registers under HKCU; HKLM is not writable without elevation.
$uninstKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$listed"
if (-not (Test-Path $uninstKey)) { throw "not listed under installed apps: $uninstKey missing" }
Write-Host "Registered as $((Get-ItemProperty $uninstKey).DisplayName) $((Get-ItemProperty $uninstKey).DisplayVersion)"
Write-Host 'Launching installed app'
$app = Start-Process -FilePath $exe -PassThru
# The app writes nothing to stdout when started from PowerShell; find its API port via listening sockets.
$port = $null
for ($i = 0; $i -lt 60 -and -not $port; $i++) {
  Start-Sleep -Milliseconds 500
  if ($app.HasExited) { throw "app exited with code $($app.ExitCode)" }
  $conn = Get-NetTCPConnection -State Listen -OwningProcess $app.Id -ErrorAction SilentlyContinue | Where-Object LocalAddress -eq '127.0.0.1' | Select-Object -First 1
  if ($conn) { $port = $conn.LocalPort }
}
if (-not $port) { Stop-Process -Id $app.Id -Force; throw 'app never opened its API port' }
$auth = Invoke-RestMethod "http://127.0.0.1:$port/api/auth"
if ($null -eq $auth.required) { throw 'unexpected /api/auth answer' }
$html = Invoke-WebRequest "http://127.0.0.1:$port/" -UseBasicParsing
if ($html.Content -notmatch 'id="root"') { throw 'UI not served' }
Write-Host "API on port $port, UI served"
Stop-Process -Id $app.Id -Force
Write-Host 'Uninstalling'
$u = Start-Process -FilePath $uninst.FullName -ArgumentList '/S' -Wait -PassThru
if ($u.ExitCode -ne 0) { throw "uninstaller exit code $($u.ExitCode)" }
Start-Sleep -Seconds 2
if (Test-Path $exe) { throw 'binary still present after uninstall' }
if (Test-Path $uninstKey) { throw 'installed-apps entry still present after uninstall' }
Write-Host 'Windows smoke test passed'
