# ZIME for Windows (`zime4windows`)

基于 [`zime-core`](https://github.com/Zhizhu0/zime-core) 无模式智能混输核心引擎、[`zime-runtime`](https://github.com/Zhizhu0/zime-runtime) 跨平台运行时与 [`zime-packs`](https://github.com/Zhizhu0/zime-packs) 远端扩展包仓库打造的 **Windows 11 TSF 系统输入法前端**。

## 架构概览

采用经典 **TSF COM 客户端 + 后台常驻引擎与 UI 服务** 双进程架构：

1. **`zime-tsf.dll`（C++20 / Win32 COM，静态链接 CRT `/MT`）**
   - 注册到 Windows 系统 `Win + Space` 输入法列表（中文简体 `0x0804`），完整支持桌面 Win32 应用与 Win11 UWP/AppContainer 应用（如 Win11 记事本、Edge、Chrome、VS Code、微信等）。
   - 支持光标内嵌组合串（Inline Preedit + 靛蓝虚线下划线）与精确光标位置追踪（`ITfContextView::GetTextExt`）。
   - 集成 Windows 任务栏输入法图标（`ITfLangBarItemButton`），右键弹出菜单：**设置**、**软键盘**。
   - 通过命名管道 `\\.\pipe\ZimeImePipe` 与 `zime-server.exe` 通信，并在未启动时自动拉起后台服务。

2. **`zime-server.exe`（Rust + Direct2D / DirectWrite + `zime-runtime` + `zime-core` + GitHub `zime-packs`）**
   - 通过 Cargo Git 依赖链接 [`zime-runtime`](https://github.com/Zhizhu0/zime-runtime) 与 [`zime-core`](https://github.com/Zhizhu0/zime-core)（单仓库克隆即可直接构建；本地多仓联调时可在上级目录配置 `.cargo/config.toml` 的 `[patch]` 自动指向本地源码），并自动从 `https://github.com/Zhizhu0/zime-packs` 拉取基础词库、词/字双轨 3-gram 语言模型、双拼方案（含小鹤/自然码/微软/搜狗/智能ABC）、数字/符号预设、空间键盘布局及按需下载的领域词典包至本地 `packs/` 目录；个人画像持久保存在用户数据目录 `data/user_profile.json`。
   - **候选词悬浮窗（Direct2D 分层抗锯齿毛玻璃卡片）**：自适应系统深浅色模式与高分屏 DPI，显示双拼方案徽章、各通道配色下划线与 1–7 编号候选词，支持鼠标悬停/点击选词与翻页且绝不抢夺输入框焦点。
   - **系统托盘图标**：同样提供右键两项菜单：**设置**、**软键盘**。
   - **可视化设置界面**：覆盖 `zime-core` 的全部配置项（六大通道开关与权重/边偏置、双拼内置/扩展包/自定义键位图、数字/符号预设与重码映射、解码器全部 14 项参数、纠错与模糊音、上下文感知与实时日志、空间模型与自定义键盘几何布局、个性化衰减与按键条件偏好 `code_prefs` 及热添加用户词典、**外部领域词典包热插拔管理**、词库/模型路径及 JSON 导入导出），底部内置实时解码测试沙盒。
   - **手机风格软键盘（Direct2D 无焦点窗口）**：默认使用手机 26 键居中布局（支持实时切换手机/PC 布局），点击键盘画布任意位置均计算精确归一化坐标 `(x, y) ∈ [0, 1] × [0, 1]` 并以 `InputToken::TouchPoint` 送入 `zime-core` 进行空间高斯消歧，点击候选词或空格直接上屏至当前输入框。

## 编译与安装

### 1. 一键构建单文件 Windows 安装程序（推荐）

```powershell
powershell -ExecutionPolicy Bypass -File .\build_installer.ps1
```

产物输出至 `dist\ZIME-Setup-x64.exe`，双击运行即可图形化安装（自动分离程序目录与用户数据目录）。

### 2. 仅编译程序与 TSF DLL（开发者模式）

```powershell
powershell -ExecutionPolicy Bypass -File .\build_all.ps1
```

产物输出至 `dist\`：
- `dist\zime-server.exe`
- `dist\zime-tsf.dll`

### 3. 注册为 Windows 系统输入法（需以管理员身份运行 PowerShell）

```powershell
powershell -ExecutionPolicy Bypass -File .\install_ime.ps1
```

安装完成后：
- 按 **`Win + Space`** 切换至 **「ZIME 无模式智能输入法」**，即可在任意输入框直接打字。
- **右键任务栏 ZIME 输入法图标（或系统托盘 ZIME 图标）**，弹出菜单：
  - **设置**：可视化修改 `zime-core` 全部配置项并实时生效。
  - **软键盘**：打开/隐藏手机风格软键盘，输入归一化坐标并直接上屏。

### 4. 快捷键说明

| 按键 | 作用 |
| --- | --- |
| `a-z` / `;` / 标点 | 无模式混输（双拼/全拼/简拼/数字/英文/符号自动识别） |
| `Space` | 上屏当前高亮候选词（并自动学习至个性化衰减模型） |
| `1` – `7` | 选定当前页对应序号候选（支持整句上屏或逐词/逐字部分上屏，剩余部分自动承接 3-gram 上下文续解） |
| `'`（单引号） | 组合状态下切换「混合候选 / 纯单字模式」（支持 256 同音字翻页选字） |
| `Enter` / `Shift+Enter` | 上屏已选+原始输入串 / 上屏当前预测整句 |
| `↑` `↓` `←` `→` / `Tab` | 切换选中候选词 |
| `[` / `]` 或 `-` / `=` 或 `PgUp` / `PgDn` | 上一页 / 下一页候选 |
| `Backspace` / `Esc` | 优先撤销上一步部分选词，否则退格删除按键 / 取消组合 |
| 单击 `Shift` 或左键托盘图标 | 切换混输模式 / 英文直出模式 |

### 5. 卸载（管理员权限）

```powershell
powershell -ExecutionPolicy Bypass -File .\uninstall_ime.ps1
```
