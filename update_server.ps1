param(
    [switch]$Offline
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

$CargoOfflineArgs = @()
if ($Offline) { $CargoOfflineArgs += "--offline" }

Write-Host "=== [1/3] 编译最新 zime-server.exe (Rust + zime-runtime + zime-core) ===" -ForegroundColor Cyan
Push-Location $Root
$prev = $ErrorActionPreference; $ErrorActionPreference = "Continue"
& cargo build --release @CargoOfflineArgs -p zime-server
$code = $LASTEXITCODE
$ErrorActionPreference = $prev
Pop-Location
if ($code -ne 0) { throw "cargo build 失败" }

Write-Host "=== [2/3] 重启 zime-server.exe 并更新 dist/ ===" -ForegroundColor Cyan
Get-Process -Name "zime-server" -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
Copy-Item -Force (Join-Path $Root "target\release\zime-server.exe") (Join-Path $Root "dist\zime-server.exe")

Write-Host "=== [3/3] 启动新版 zime-server.exe ===" -ForegroundColor Cyan
Start-Process -FilePath (Join-Path $Root "dist\zime-server.exe")
Write-Host "更新完成！无需重新注册 zime-tsf.dll，即可直接使用新内核。" -ForegroundColor Green
