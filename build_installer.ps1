param(
    [switch]$Offline
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

$CargoOfflineArgs = @()
if ($Offline) { $CargoOfflineArgs += "--offline" }

Write-Host "=== [1/4] 编译最新 zime-server.exe (Rust + zime-runtime + zime-core) ===" -ForegroundColor Cyan
Push-Location $Root
$prev = $ErrorActionPreference; $ErrorActionPreference = "Continue"
& cargo build --release @CargoOfflineArgs -p zime-server
$code = $LASTEXITCODE
$ErrorActionPreference = $prev
Pop-Location
if ($code -ne 0) { throw "编译 zime-server 失败" }

$ServerExe = Join-Path $Root "target\release\zime-server.exe"
$IcoPath = Join-Path $Root "zime-tsf\zime.ico"
$IcoEnPath = Join-Path $Root "zime-tsf\zime_en.ico"

Write-Host "=== [2/4] 生成高分矢量图标 zime.ico / zime_en.ico ===" -ForegroundColor Cyan
$icoProc = Start-Process -FilePath $ServerExe -ArgumentList "--generate-ico", "`"$IcoPath`"" -Wait -PassThru
if ($icoProc.ExitCode -ne 0 -or -not (Test-Path $IcoPath)) {
    throw "生成 zime.ico 失败"
}
$icoEnProc = Start-Process -FilePath $ServerExe -ArgumentList "--generate-ico-en", "`"$IcoEnPath`"" -Wait -PassThru
if ($icoEnProc.ExitCode -ne 0 -or -not (Test-Path $IcoEnPath)) {
    throw "生成 zime_en.ico 失败"
}

Write-Host "=== [3/4] 编译最新 Windows TSF COM DLL (zime-tsf.dll, x64 /MT) ===" -ForegroundColor Cyan
$BuildDir = Join-Path $Root "zime-tsf\build"
$CacheFile = Join-Path $BuildDir "CMakeCache.txt"
$ExpectedSrc = (Join-Path $Root "zime-tsf").Replace('\', '/')
$NeedReconfig = -not (Test-Path (Join-Path $BuildDir "zime_tsf.sln"))
if (-not $NeedReconfig -and (Test-Path $CacheFile)) {
    $cacheText = Get-Content -Raw $CacheFile
    if ($cacheText -notmatch [regex]::Escape("CMAKE_HOME_DIRECTORY:INTERNAL=$ExpectedSrc")) {
        Write-Host "  检测到仓库路径变更，重建 CMake 缓存..." -ForegroundColor Yellow
        Remove-Item -Recurse -Force $BuildDir
        $NeedReconfig = $true
    }
}
if ($NeedReconfig) {
    cmake -S (Join-Path $Root "zime-tsf") -B $BuildDir -A x64
    if ($LASTEXITCODE -ne 0) { throw "cmake 配置失败" }
}
cmake --build $BuildDir --config Release
if ($LASTEXITCODE -ne 0) { throw "cmake 编译 zime-tsf.dll 失败" }

Write-Host "=== [4/4] 打包单文件 Windows 安装程序 (ZIME-Setup-x64.exe) ===" -ForegroundColor Cyan
Push-Location $Root
$prev = $ErrorActionPreference; $ErrorActionPreference = "Continue"
& cargo build --release @CargoOfflineArgs -p zime-installer
$code = $LASTEXITCODE
$ErrorActionPreference = $prev
Pop-Location
if ($code -ne 0) { throw "编译 zime-installer 失败" }

$DistDir = Join-Path $Root "dist"
New-Item -ItemType Directory -Force -Path $DistDir | Out-Null
$SetupExe = Join-Path $DistDir "ZIME-Setup-x64.exe"
Copy-Item -Force (Join-Path $Root "target\release\zime-installer.exe") $SetupExe

$szMB = [Math]::Round((Get-Item $SetupExe).Length / 1MB, 2)
Write-Host ""
Write-Host "安装包打包完成！" -ForegroundColor Green
Write-Host "  输出路径: $SetupExe ($szMB MB)" -ForegroundColor Green
Write-Host "  功能说明:" -ForegroundColor Yellow
Write-Host "    - 双击运行（自动请求管理员 UAC）"
Write-Host "    - 自动卸载旧版 zime4windows 程序，绝不删除任何用户数据/词库文件"
Write-Host "    - 支持自定义「程序安装目录」（默认 C:\Program Files\ZIME）"
Write-Host "    - 支持自定义「用户数据目录」（默认 %LOCALAPPDATA%\ZIME，与程序目录分离）"
Write-Host "    - 支持在 Windows「设置 -> 应用」中卸载（同样完整保留用户数据目录）"
