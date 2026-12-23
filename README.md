<div align="center">
  <img src="assets/icons/nianlai.png" alt="拈来 Nianlai Logo" width="96" height="96" />
  <h1>拈来 · Nianlai</h1>
  <p><strong>让文件、算式与剪切板信手拈来</strong></p>
  <p>基于 Rust 与 <code>gpui-kit 1.0</code> 构建的轻量级 Windows 桌面启动器与效率工具，支持中文拼音模糊搜索、可选 NTFS/USN 极速索引、插件化架构与安装/便携双模式交付。</p>

  <p>
    <a href="https://github.com/ppixiu/nianlai/releases"><img src="https://img.shields.io/badge/release-v0.2.0-0f766e?style=flat-square" alt="Release v0.2.0" /></a>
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

## 核心特性

- **双模搜索与中文拼音匹配**
  - 按 `Alt+Space` 呼出快搜 / 完整搜索窗口，支持**全拼、简拼（首字母）、多音字与中英混排**（`ib-pinyin` + `nucleo-matcher`）。
  - 自动发现开始菜单和 Windows AppsFolder 中的程序，补充 App Paths 注册项和已登记安装目录。搜索结果异步提取 `.exe` / `.lnk` / `.url` / `.msi` 原生图标，目录与常见文件后缀即时展示定制矢量分类图标。
- **双引擎文件索引与快照缓存**
  - 可选安装独立提权的 `nianlai-indexd` Windows 服务，利用 NTFS `$MFT` / `USN` 日志实现高速全盘索引。
  - 无服务或服务断连时自动无感回退至目录扫描 + `notify` 实时监听，回退模式支持本地紧凑快照预水合与增量排除规则。
- **精准计算器（`nianlai-ext-calc`）**
  - 基于 `i128` 精确十进制引擎（如 `0.1+0.2=0.3`，无浮点误差），支持全角 / Unicode 算符、千分位输入、百分比与整数幂，回车一键复制纯数字结果。
- **截图编辑与贴图（`nianlai-ext-capture`）**
  - 按 `Alt+A` 或从系统托盘快捷入口呼出跨屏截图遮罩，支持矩形/箭头/画笔/马赛克/文字标注、撤销重做、复制到剪切板、保存为 PNG 以及贴图到桌面。
  - 贴图窗口支持自由拖动、滚轮缩放与右键菜单（复制/保存/关闭），也可直接通过 `Alt+P` 或搜索结果右键将本地图片贴图到桌面；插件设置页支持开关「截图时隐藏拈来窗口」（默认关闭，直接所见即所得冻结画面）。
- **剪切板管理（`nianlai-ext-clipboard`）**
  - 按 `Alt+V` 或从系统托盘快捷入口呼出独立弹窗，支持文本、图片与文件列表历史、`SHA-256` 去重、固定保护、隐私格式自动过滤及沙箱隔离存储。
  - 与右键菜单联动，提供跨插件动作「复制文件到剪切板」，底部快捷键角标实时同步当前绑定。
- **轻量文件预览（`nianlai-ext-preview`）**
  - 纯文本 / 配置 / 日志 / 常见代码采用异步有界滑动窗口流式加载，低内存预览超大文件。
  - 支持 Markdown 渲染与常见光栅图缩略图（Windows `IShellItemImageFactory` + `image` 回退与磁盘缓存）；复杂格式预留给后续插件扩展。
- **右键菜单分组置顶 & 6 页签设置**
  - 右键菜单按「核心操作 → 扁平置顶高级项 → 按插件名分组的二级菜单」组织。
  - 设置界面分为「通用 / 索引 / 功能 / 外观 / 插件 / 关于」，内置 6 套 Material 3 主题（青绿 / 蓝紫 / 樱粉 / 琥珀 / 深邃 / 浅色）、字体与显示缩放、预览后缀冲突裁决，以及全局快捷键冲突检测与一键「重新注册」。
- **风格一致的安装 / 卸载向导与便携版**
  - 原生 GUI 安装器与主程序风格一致，自动识别当前权限推荐安装范围（用户目录免管理员 / 系统目录），支持自定义目录、原位安全升级、不兼容大版本提醒以及已有 `NianlaiIndexd` 服务覆盖确认。
  - 同时提供免安装便携版 ZIP，内置 `portable` 标记，开箱即用。
- **解耦与最小权限插件架构**
  - 所有内置模块遵循统一扩展契约（`nianlai-ext-sdk` / `nianlai-ui-sdk` / `nianlai-design`），实现读写分离权限校验、激活世代句柄吊销与隔离存储；平台实现收敛于 `nianlai-platform`，为后续多端适配保留清晰边界。

## 下载与安装

前往 [GitHub Releases](https://github.com/ppixiu/nianlai/releases) 下载对应版本：

| 发行版             | 文件名                               | 适用场景                                                                              |
| :----------------- | :----------------------------------- | :------------------------------------------------------------------------------------ |
| **安装版（推荐）** | `nianlai-<version>-x64-setup.exe`    | 包含图形化安装/卸载向导、快捷方式、开机自启与可选 Windows 索引服务（`NianlaiIndexd`） |
| **便携版**         | `nianlai-<version>-x64-portable.zip` | 解压后双击 `nianlai-app.exe` 即可运行；不自动注册提权服务，所有数据随目录迁移         |
| **校验文件**       | `SHA256SUMS.txt`                     | 用于核对安装包与便携包的 SHA-256 哈希                                                 |

### 完整性与来源校验

```powershell
# 核对 SHA-256
Get-FileHash .\nianlai-0.2.0-x64-setup.exe -Algorithm SHA256

# 验证 GitHub Actions 构建来源证明（需安装 GitHub CLI）
gh attestation verify nianlai-0.2.0-x64-setup.exe --repo ppixiu/nianlai
```

## 默认快捷键

| 快捷键      | 功能                      | 说明                               |
| :---------- | :------------------------ | :--------------------------------- |
| `Alt+Space` | 呼出 / 切换搜索窗口       | 可在「设置 → 功能 → 快捷键」自定义 |
| `Alt+A`     | 开始截图 / 标注编辑       | 支持跨屏截图、标注、保存与贴图     |
| `Alt+P`     | 贴图到桌面                | 将当前截图选区快速贴在桌面上       |
| `Alt+V`     | 打开 / 隐藏剪切板历史面板 | 实时同步当前绑定至面板底部角标     |

> 如快捷键被系统或其他软件占用，主程序状态栏会给出提示，可在「设置 → 功能 → 快捷键」查看占用状态、更换组合键或点击「重新注册」。

## 索引目录和排除规则

- Windows 默认搜索现有的桌面、文档、下载、图片、视频和音乐，并从开始菜单、应用目录、已登记的安装路径及系统工具发现程序。设置只列出用户自己添加的目录。在「设置 → 索引 → 排除规则」可排除指定目录。升级继续使用已保存的排除规则和自定义目录。以前仅通过分组开关停用的目录会重新纳入默认范围，可为对应目录添加排除规则。
- 新配置默认保留 `target`、`dist`、`build` 和 `*.cache`，已有配置沿用原来的开关。显式选择的根目录可以覆盖开发目录预设，仍受系统目录规则和自定义排除规则约束。
- 新建的通配规则中，`*` 只匹配一层，`**` 可跨目录，末尾的 `/` 表示只匹配目录。例如 `work/*/out/` 会排除 `work/a/out/`，但保留 `work/a/b/out/`。旧版通配规则保留原来的匹配方式。
- NTFS 日志记录不包含可靠的文件大小。启用大小上限后，索引服务会改用目录扫描读取元数据。应用自身的索引快照和日志目录始终排除，避免保存快照触发重复扫描。

快搜与完整搜索使用同一索引范围和查询排序。没有输入时，快搜和完整搜索先显示最近打开的程序，结合打开频率和时间排序，再按近期新增或修改时间排列程序和文件，最后按默认顺序补齐。完整搜索每页加载 100 条索引结果，滚动接近末尾时自动追加。关键词在结果标题的原文中高亮，支持中英文、拼音和模糊匹配。

添加目录会补扫新增范围，排除目录会裁剪对应结果。已选 U 盘目录按卷身份恢复。无 USN 支持的卷使用目录遍历。

## 数据存储位置

| 模式                               | 默认路径                          |
| :--------------------------------- | :-------------------------------- |
| 安装版（用户态数据）               | `%LOCALAPPDATA%\nookloom\nianlai` |
| 安装版（索引服务系统态数据）       | `%ProgramData%\nookloom\nianlai`  |
| 便携版（存在 `portable` 标记文件） | `<程序所在目录>\nianlai-data`     |

## 项目结构

本仓库为包含 16 个 crate 的 Cargo Workspace：

```text
nianlai/
├── apps/
│   ├── nianlai-app/          # 主程序（普通权限，常驻系统托盘）
│   ├── nianlai-indexd/       # Windows 独立 NTFS/USN 索引服务（可选提权）
│   └── nianlai-installer/    # 原生 GUI 安装 / 卸载程序（尾附自解压）
├── assets/                   # 图标、吉祥物与 6 套 Material 3 主题 JSON
├── crates/
│   ├── nianlai-ext-sdk/      # 扩展契约、Manifest、权限与贡献点类型
│   ├── nianlai-core/         # 扩展生命周期、权限代理、配置与热键管理
│   ├── nianlai-index/        # 内存索引、拼音匹配、目录扫描与快照持久化
│   ├── nianlai-ipc/          # 命名管道只读 IPC 协议与自动回退
│   ├── nianlai-store/        # SQLite、KV、Blob 与原子写存储实现
│   ├── nianlai-platform/     # 跨平台 trait 边界与 Windows 原生实现
│   ├── nianlai-design/       # 风格解耦的设计 token 与语义组件库
│   ├── nianlai-ui-sdk/       # 插件自定义 UI 贡献点契约
│   ├── nianlai-ui/           # 搜索窗、设置窗与托盘面板宿主
│   └── extensions/           # 内置功能模块（calc / preview / context-menu / clipboard）
└── scripts/build-release.ps1 # Windows Release 安装版与便携版构建脚本
```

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
cargo run -p nianlai-app

# 构建 Release 安装版、便携版与 SHA256SUMS.txt（输出至 dist/）
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/build-release.ps1
```

`scripts/build-release.ps1` 支持以下常用参数：

- `-Target all|installed|portable`：指定构建目标（默认 `all`）
- `-Offline`：向 Cargo 传递 `--offline`
- `-SkipTests` 跳过脚本内的 `cargo test --workspace --locked`
- `-OutDir <path>`：自定义输出目录（默认 `dist`）
- `-MinCompatibleVersion <semver>`：写入安装包的最小兼容版本，用于跨大版本/不兼容升级提示

## 开源协议

本项目基于 **Apache-2.0** 协议开源。
