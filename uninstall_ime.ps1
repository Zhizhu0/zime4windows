#Requires -RunAsAdministrator
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$DllPath = Join-Path $Root "dist\zime-tsf.dll"

Write-Host "=== [1/2] 停止 ZIME 后台服务 ===" -ForegroundColor Cyan
Get-Process -Name "zime-server" -ErrorAction SilentlyContinue | Stop-Process -Force

if (Test-Path $DllPath) {
    Write-Host "=== [2/2] 注销 Windows TSF 系统输入法 ===" -ForegroundColor Cyan
    Start-Process -FilePath "regsvr32.exe" -ArgumentList "/u", "/s", "`"$DllPath`"" -Wait
}

Write-Host "ZIME 输入法已卸载。" -ForegroundColor Green
