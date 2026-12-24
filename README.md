<div align="center">
  <img src="assets/icons/nianova.png" alt="Nianova Logo" width="96" height="96" />
  <h1>Nianova</h1>
  <p><strong>文件、应用与效率工具，一键即达</strong></p>
  <p>基于 Rust 与 <code>gpui-kit 1.0</code> 构建的轻量级 Windows 桌面启动器与效率工具，集成了中文拼音模糊搜索、NTFS/USN 极速索引、HDR 截图编辑与贴图、剪切板历史、精准计算器、轻量文件预览与插件化扩展架构。</p>

  <p>
    <a href="https://github.com/ppixiu/nianova/releases"><img src="https://img.shields.io/badge/release-v0.2.0-0f766e?style=flat-square" alt="Release v0.2.0" /></a>
    <img src="https://img.shields.io/badge/platform-Windows%20x64-0078d4?style=flat-square" alt="Platform Windows x64" />
    <img src="https://img.shields.io/badge/Rust-Edition%202024-b7410e?style=flat-square" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/UI-gpui--kit%201.0-175e60?style=flat-square" alt="UI gpui-kit 1.0" />
    <img src="https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square" alt="License Apache-2.0" />
  </p>
</div>

---

## 界面预览

|                                   快搜模式（青绿主题）                                   |                                  完整搜索与预览（深邃主题）                                   |
| :--------------------------------------------------------------------------------------: | :-------------------------------------------------------------------------------------------: |
| <img src="assets/screenshots/search-quick.png" alt="快搜模式（青绿主题）" width="440" /> | <img src="assets/screenshots/search-full.png" alt="完整搜索与预览（深邃主题）" width="440" /> |
|                            **设置界面（6 页签 · 索引管理）**                             |                                     **原生 GUI 安装向导**                                     |
|   <img src="assets/screenshots/settings.png" alt="设置界面（索引管理）" width="440" />   |      <img src="assets/screenshots/installer.png" alt="原生 GUI 安装向导" width="440" />       |

---

## 核心功能

### 1. 双模搜索、中文拼音与智能排序
- **快搜 ↔ 完整搜索**：按 `Alt+Space` 呼出快搜窗口，再次按键或点击按钮以 280ms 动画平滑展开至完整搜索视图，支持按分类筛选（全部 / 应用 / 文档 / 图片 / 视频 / 音频 / 代码 / 压缩包 / 文件夹 / 其他）。
- **拼音与模糊匹配**：基于 `ib-pinyin` + `nucleo-matcher`，支持**全拼、简拼（首字母）、多音字与中英混排**，并在结果标题原文中实时高亮命中区间。
- **统一排序与分页**：快搜（前 50 条）与完整搜索（每页 100 条，滚动接近末尾自动追加）共用同一索引与排序模型。无输入时优先展示近 30 天常用程序（结合打开频率与时间衰减），再按近期新增/修改时间排列程序与文件。
- **应用发现与原生图标**：自动发现开始菜单、Windows AppsFolder（UWP/Shell 应用）、App Paths 注册项与已登记安装目录；异步提取 `.exe` / `.lnk` / `.url` / `.msi` 原生图标并磁盘缓存，目录与常见后缀即时显示定制矢量图标。
- **核心文件操作**：内置打开、打开所在位置、复制路径、内联重命名与移至回收站删除。

### 2. 双引擎文件索引与快照缓存
- **NTFS/USN 独立索引服务（`nianova-indexd`）**：可选安装提权 Windows 服务，通过 NTFS `$MFT` / `USN` 日志实现高速索引与实时监听；服务严格保持只读边界，命名管道仅向当前用户 SID 授权，不暴露任何文件修改/执行操作。
- **无感自动回退与快照预水合**：未安装服务、服务断连或卷不支持 USN 时，自动无缝切换至 Rayon 并行目录扫描 + `notify` 实时监听；回退模式支持本地紧凑快照启动预水合与后台静默刷新。
- **增量更新与卷身份绑定**：添加目录增量补扫，排除目录即时裁剪；已选移动硬盘 / U 盘目录按卷 GUID 与序列号绑定，离线自动撤回、重新挂载换盘符后自动恢复。

### 3. 截图编辑与桌面贴图（`nianova-ext-capture`）
- **跨屏截图与 HDR 色彩适配**：按 `Alt+A` 或从托盘入口呼出跨屏截图遮罩，基于 Windows Graphics Capture + D3D11 按显示器物理像素与 DPI 精确冻结画面；HDR / 高级色彩显示器通过 FP16 scRGB 逐屏校正并色调/色域映射至标准 SDR sRGB，避免截图过曝泛白。
- **矢量标注与无损马赛克**：支持矩形、箭头、画笔、马赛克（直接采样原冻结帧，多次涂抹不失真）与文字标注，支持撤销 / 重做、复制到剪切板、保存为 PNG 以及贴图到桌面。
- **置顶贴图与本地图片贴图**：贴图窗口支持跨应用置顶、自由拖动、滚轮缩放及右键菜单（复制 / 保存 / 关闭）；支持按 `Alt+P` 或在搜索结果中右键将本地图片直接贴图。插件设置页可开关「截图时隐藏 Nianova 窗口」（默认关闭，直接所见即所得冻结画面）。

### 4. 剪切板历史管理（`nianova-ext-clipboard`）
- **多格式历史与筛选**：按 `Alt+V` 或从托盘入口呼出独立弹窗，自动记录文本、图片与文件列表，支持「全部 / 文本 / 图片 / 文件 / 已收藏」筛选、关键词搜索与键盘导航。
- **去重、隐私过滤与安全存储**：基于 `SHA-256` 自动去重，自动跳过密码管理器等敏感隐私格式（如 `ExcludeClipboardContentFromMonitorProcessing`）；支持收藏保护、可配置历史条数/总占用/单条上限与 LRU 自动清理（保留已收藏项），图片经逻辑 `BlobRef` 沙箱存储，便携迁移不断链。
- **跨插件联动**：提供右键菜单动作「复制文件到剪切板」；支持一键粘贴回原窗口（高权限目标窗口自动降级为已复制提示），面板底部角标实时同步当前快捷键。

### 5. 精准计算器（`nianova-ext-calc`）
- 在搜索框输入算式即在结果顶部实时展示计算值，基于 `i128` 精确十进制引擎（如 `0.1+0.2=0.3`，无浮点误差）。
- 支持全角 / Unicode 算符、千分位输入、百分比、取模与整数幂，按 `Enter` 一键复制纯数字结果；插件设置页可自定义小数精度与千分位分隔符显示。

### 6. 轻量文件预览（`nianova-ext-preview`）
- **超大文本流式预览**：纯文本、配置、日志与常见代码采用异步有界滑动窗口按需读取（`32 KiB`/块，最多驻留 4 块 ≈ `128 KiB`），支持「加载后续 / 回到开头」，低内存预览大文件。
- **Markdown 与图片缩略图**：内置 Markdown 渲染与常见光栅图缩略图（优先调用 Windows `IShellItemImageFactory` 并磁盘缓存，辅以有界 `image` 回退）；复杂格式留给后续扩展插件按优先级与路由接管。

### 7. 右键高级菜单、托盘面板与 6 页签设置
- **分层右键菜单（`nianova-ext-context-menu`）**：固定按「核心操作 → 扁平置顶高级项 → 按插件名分组的二级菜单」展示，内置复制文件名、复制所在目录、复制带引号路径动作，可在设置中自由管理置顶与排序。
- **自定义托盘面板**：点击系统托盘图标锚定弹出，展示当前索引状态、官方快捷入口（带实时快捷键角标）、开机自启与暂停/恢复索引开关。
- **6 页签设置中心**：涵盖「通用 / 索引 / 功能 / 外观 / 插件 / 关于」：
  - 内置 **6 套 Material 3 主题**（青绿 / 蓝紫 / 樱粉 / 琥珀 / 深邃 / 浅色）、系统字体选择与字号/UI 缩放调节；
  - 支持全局快捷键就地录制、内部与系统占用检测及一键「重新注册」；
  - 支持预览后缀冲突路由裁决及各内置插件的独立启停与专属配置。

### 8. 安装 / 卸载向导与插件化架构
- **双模式交付**：提供原生 GUI 安装/卸载程序（自动按当前权限推荐用户目录免管理员或系统目录安装，支持自定义路径、原位安全升级、不兼容大版本提示与 `NianovaIndexd` 服务覆盖确认），同时提供内置 `portable` 标记的免安装便携版 ZIP。
- **解耦最小权限插件架构**：所有内置功能均基于统一契约（`nianova-ext-sdk` / `nianova-ui-sdk` / `nianova-design`）实现读写分离权限校验、激活世代句柄吊销与沙箱存储；平台实现收敛于 `nianova-platform`，为后续多端适配预留清晰边界。

---

## 下载与安装

前往 [GitHub Releases](https://github.com/ppixiu/nianova/releases) 下载对应版本：

| 发行版             | 文件名                               | 适用场景                                                                              |
| :----------------- | :----------------------------------- | :------------------------------------------------------------------------------------ |
| **安装版（推荐）** | `nianova-<version>-x64-setup.exe`    | 包含图形化安装/卸载向导、快捷方式、开机自启与可选 Windows 索引服务（`NianovaIndexd`） |
| **便携版**         | `nianova-<version>-x64-portable.zip` | 解压后双击 `nianova-app.exe` 即可运行；不自动注册提权服务，所有数据随目录迁移         |
| **校验文件**       | `SHA256SUMS.txt`                     | 用于核对安装包与便携包的 SHA-256 哈希                                                 |

### 完整性与来源校验

```powershell
# 核对 SHA-256
Get-FileHash .\nianova-0.2.0-x64-setup.exe -Algorithm SHA256

# 验证 GitHub Actions 构建来源证明（需安装 GitHub CLI）
gh attestation verify nianova-0.2.0-x64-setup.exe --repo ppixiu/nianova
```

---

## 默认快捷键

| 快捷键      | 功能                      | 说明                                       |
| :---------- | :------------------------ | :----------------------------------------- |
| `Alt+Space` | 呼出 / 切换搜索窗口       | 再次按下可在快搜与完整搜索间平滑切换       |
| `Alt+A`     | 开始截图 / 标注编辑       | 支持跨屏选区、HDR 适配、标注、保存与贴图   |
| `Alt+P`     | 贴图到桌面                | 将当前截图选区快速贴在桌面上               |
| `Alt+V`     | 打开 / 隐藏剪切板历史面板 | 实时同步当前绑定至面板底部角标与托盘入口   |

> 所有快捷键均可在「设置 → 功能 → 快捷键」或对应插件详情页自定义。若快捷键被系统或其他软件占用，主程序状态栏会给出提示，可在设置中查看占用状态、更换组合键或点击「重新注册」。

---

## 索引范围与排除规则

- **默认范围与自定义目录**：Windows 默认索引当前用户的桌面、文档、下载、图片、视频和音乐目录，并自动发现开始菜单、AppsFolder、已登记安装路径及系统工具中的程序；「设置 → 索引」中可自由追加或移除自定义根目录，也可通过排除规则屏蔽任意默认子目录。
- **预置与自定义排除规则**：支持按目录、通配符、扩展名、隐藏/系统属性与文件大小上限过滤，并提供「开发目录」「临时文件」「系统与缓存」三套可逐条编辑的预置规则包（默认开发规则包保留 `target`、`dist`、`build` 与 `*.cache`，显式添加的根目录可覆盖开发目录预设，仍受系统目录与自定义规则约束）。
- **通配语法**：`*` 匹配单层路径，`**` 可跨多级目录，末尾加 `/` 表示仅匹配目录（例如 `work/*/out/` 会排除 `work/a/out/`，但保留 `work/a/b/out/`）。
- **特殊说明**：启用文件大小上限后，由于 NTFS USN 日志本身不含可靠文件大小，索引服务会自动改用目录扫描读取元数据；应用自身的索引快照与日志目录始终自动排除，避免落盘触发重复扫描。

---

## 运行模式与数据存储

应用启动时自动判定运行模式（可在「设置 → 关于」查看当前模式并一键打开数据目录）：

| 运行模式                               | 默认数据路径                      | 说明                                               |
| :------------------------------------- | :-------------------------------- | :------------------------------------------------- |
| **安装模式（用户态主程序）**           | `%LOCALAPPDATA%\nookloom\nianova` | 默认安装版存储位置，含配置、数据库、缓存与日志     |
| **安装模式（索引服务系统态数据）**     | `%ProgramData%\nookloom\nianova`  | `nianova-indexd` Windows 服务的独立 Machine 作用域 |
| **便携模式（存在 `portable` 标记文件）** | `<程序所在目录>\nianova-data`     | 整目录迁移即可完整保留配置、历史与图片 Blob        |
| **自定义模式（`--data-dir <path>`）**  | 指定目录                          | 适用于开发调试或隔离多套运行环境                   |

---

## 项目结构

本仓库为包含 17 个 crate 的 Cargo Workspace：

```text
nianova/
├── apps/
│   ├── nianova-app/          # 主程序（普通权限，常驻系统托盘）
│   ├── nianova-indexd/       # Windows 独立 NTFS/USN 索引服务（可选提权）
│   └── nianova-installer/    # 原生 GUI 安装 / 卸载程序（尾附自解压）
├── assets/                   # 图标、吉祥物、界面截图与 6 套 Material 3 主题 JSON
├── crates/
│   ├── nianova-ext-sdk/      # 扩展契约、Manifest、权限与贡献点类型
│   ├── nianova-core/         # 扩展生命周期、权限代理、配置与热键管理
│   ├── nianova-index/        # 内存索引、拼音匹配、排序分页、目录扫描与快照持久化
│   ├── nianova-ipc/          # 命名管道只读 IPC 协议与自动回退
│   ├── nianova-store/        # SQLite、KV、Blob 与原子写存储实现
│   ├── nianova-platform/     # 跨平台 trait 边界与 Windows 原生实现
│   ├── nianova-design/       # 风格解耦的设计 token 与语义组件库
│   ├── nianova-ui-sdk/       # 插件自定义 UI 贡献点契约
│   ├── nianova-ui/           # 搜索窗、设置窗与托盘面板宿主
│   └── extensions/           # 内置功能模块（calc / capture / clipboard / context-menu / preview）
└── scripts/build-release.ps1 # Windows Release 安装版与便携版构建脚本
```

---

## 从源码构建（Windows）

### 环境要求

- Windows 10 / 11（x64）
- Rust `stable`（需支持 Edition 2024，建议 `>= 1.85`）
- Visual Studio C++ 构建工具及 **Windows SDK**（提供 `rc.exe`，用于嵌入多分辨率 `.ico` 图标资源）
- PowerShell 5.1 或 PowerShell 7（用于运行发布构建脚本）

### 常用命令

```powershell
# 检查格式并运行全工作区测试
cargo fmt --all -- --check
cargo test --workspace --locked

# 运行 Clippy 静态检查
cargo clippy --locked --workspace --all-targets -- -D warnings

# 开发模式启动主程序
cargo run -p nianova-app

# 构建 Release 安装版、便携版与 SHA256SUMS.txt（输出至 dist/）
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/build-release.ps1
```

`scripts/build-release.ps1` 常用参数：

- `-Target all|installed|portable`：指定构建目标（默认 `all`）
- `-Offline`：向 Cargo 传递 `--offline`
- `-SkipTests`：跳过脚本内的 `cargo test --workspace --locked`
- `-OutDir <path>`：自定义输出目录（默认 `dist`）
- `-MinCompatibleVersion <semver>`：写入安装包的最小兼容版本，用于跨大版本 / 不兼容升级提醒

---

## 开源协议

本项目基于 **Apache-2.0** 协议开源。
