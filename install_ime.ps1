#Requires -RunAsAdministrator
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$DistDir = Join-Path $Root "dist"
$DllPath = Join-Path $DistDir "zime-tsf.dll"
$ServerExe = Join-Path $DistDir "zime-server.exe"
$BuiltServer = Join-Path $Root "target\release\zime-server.exe"
$BuiltDll = Join-Path $Root "zime-tsf\build\Release\zime-tsf.dll"

New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

Write-Host "=== [1/4] 停止旧版 ZIME 后台服务并同步最新编译产物 ===" -ForegroundColor Cyan
Get-Process -Name "zime-server" -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300

if (Test-Path $BuiltServer) {
    Copy-Item -Force $BuiltServer $ServerExe
}
if (Test-Path $BuiltDll) {
    # Rename-before-copy trick: Windows lets you rename a loaded TSF DLL so replacement succeeds without reboot
    if (Test-Path $DllPath) {
        $oldDll = "$DllPath.old.$(Get-Date -Format 'HHmmss')"
        try { Rename-Item -Path $DllPath -NewName (Split-Path -Leaf $oldDll) -ErrorAction Stop } catch {}
    }
    Copy-Item -Force $BuiltDll $DllPath
    Get-ChildItem $DistDir -Filter "zime-tsf.dll.old.*" -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
}

if (-not (Test-Path $DllPath) -or -not (Test-Path $ServerExe)) {
    Write-Error "未找到编译产物，请先运行 build_all.ps1"
    exit 1
}

Write-Host "=== [2/4] 配置 AppContainer 权限（支持 Win11 记事本 / Edge / UWP 应用加载）===" -ForegroundColor Cyan
icacls $DistDir /grant "*S-1-15-2-1:(OI)(CI)(RX)" /grant "*S-1-15-2-2:(OI)(CI)(RX)" /T | Out-Null

Write-Host "=== [3/4] 注册 Windows TSF 系统输入法 (regsvr32 zime-tsf.dll) ===" -ForegroundColor Cyan
$proc = Start-Process -FilePath "regsvr32.exe" -ArgumentList "/s", "`"$DllPath`"" -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 注册失败，退出码: $($proc.ExitCode)"
    exit $proc.ExitCode
}

Write-Host "=== [4/4] 启动 ZIME 后台引擎与托盘服务 ===" -ForegroundColor Cyan
$CfgPath = Join-Path $Root "config\zime_config.json"
if (Test-Path $CfgPath) {
    Start-Process -FilePath $ServerExe -ArgumentList "--register-tip"
} else {
    Start-Process -FilePath $ServerExe -ArgumentList "--register-tip", "--settings"
}

Write-Host ""
Write-Host "ZIME Windows TSF 输入法安装并启动成功！" -ForegroundColor Green
Write-Host "  1. 首次安装默认未预装词库/N-gram/双拼与映射，请在设置页「扩展包资源中心」点击拉取 GitHub 清单并按需下载配置。"
Write-Host "  2. 配置完成后按 Win + Space 切换至「ZIME 无模式智能输入法」，即可在任意输入框直接打字。"
Write-Host "  3. 右键任务栏 ZIME 图标可随时打开「设置」或「软键盘」。"
