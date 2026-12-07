param(
    [switch]$Offline
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

$CargoOfflineArgs = @()
if ($Offline) { $CargoOfflineArgs += "--offline" }

Write-Host "=== [1/3] 编译 zime-server.exe (Rust + zime-runtime + zime-core) ===" -ForegroundColor Cyan
Push-Location $Root
& cargo build --release @CargoOfflineArgs
if ($LASTEXITCODE -ne 0) { throw "cargo build 失败" }
Pop-Location

$ServerExe = Join-Path $Root "target\release\zime-server.exe"
$IcoPath = Join-Path $Root "zime-tsf\zime.ico"
$IcoEnPath = Join-Path $Root "zime-tsf\zime_en.ico"

Write-Host "=== [2/3] 生成高分矢量图标 zime.ico / zime_en.ico ===" -ForegroundColor Cyan
$icoProc = Start-Process -FilePath $ServerExe -ArgumentList "--generate-ico", "`"$IcoPath`"" -Wait -PassThru
if ($icoProc.ExitCode -ne 0 -or -not (Test-Path $IcoPath)) {
    throw "生成 zime.ico 失败"
}
$icoEnProc = Start-Process -FilePath $ServerExe -ArgumentList "--generate-ico-en", "`"$IcoEnPath`"" -Wait -PassThru
if ($icoEnProc.ExitCode -ne 0 -or -not (Test-Path $IcoEnPath)) {
    throw "生成 zime_en.ico 失败"
}

Write-Host "=== [3/3] 编译 Windows TSF COM DLL (zime-tsf.dll, x64 /MT) ===" -ForegroundColor Cyan
$BuildDir = Join-Path $Root "zime-tsf\build"
if (Test-Path $BuildDir) { Remove-Item -Recurse -Force $BuildDir }
cmake -S (Join-Path $Root "zime-tsf") -B $BuildDir -A x64
if ($LASTEXITCODE -ne 0) { throw "cmake 配置失败" }
cmake --build $BuildDir --config Release
if ($LASTEXITCODE -ne 0) { throw "cmake 编译 zime-tsf.dll 失败" }

$DistDir = Join-Path $Root "dist"
New-Item -ItemType Directory -Force -Path $DistDir | Out-Null
Copy-Item -Force $ServerExe (Join-Path $DistDir "zime-server.exe")
Copy-Item -Force (Join-Path $BuildDir "Release\zime-tsf.dll") (Join-Path $DistDir "zime-tsf.dll")

Write-Host ""
Write-Host "编译完成！输出目录: $DistDir" -ForegroundColor Green
Write-Host "  - $DistDir\zime-server.exe"
Write-Host "  - $DistDir\zime-tsf.dll"
Write-Host ""
Write-Host "下一步（管理员权限运行一次即可注册到 Win+Space 系统输入法列表）:" -ForegroundColor Yellow
Write-Host "  powershell -ExecutionPolicy Bypass -File `"$Root\install_ime.ps1`""
