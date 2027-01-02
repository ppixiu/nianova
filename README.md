<div align="center">
  <img src="assets/icons/nianova.png" alt="Nianova 图标" width="80" />
  <h1>Nianova · 拈来</h1>
  <p>面向 Windows 的桌面启动器。用拼音查找文件和应用，也能截图、贴图和查看剪贴板历史。</p>
</div>

## 下载与上手

前往 [GitHub Releases](https://github.com/ppixiu/nianova/releases) 下载 Windows x64 版本。

- **安装版**（`nianova-<version>-x64-setup.exe`）可通过安装向导选装 Windows 索引服务。
- **便携版**（`nianova-<version>-x64-portable.zip`）解压后运行 `nianova-app.exe`，数据保存在解压目录下的 `nianova-data`。

| 默认快捷键 | 操作 |
| --- | --- |
| `Alt+Space` | 打开搜索，在快搜与完整搜索之间切换 |
| `Alt+A` | 截图。选区后可从工具栏进入长截图 |
| `Alt+P` | 将当前截图选区贴到桌面 |
| `Alt+V` | 打开剪贴板历史 |

长截图的自动模式下，鼠标移入选区开始滚动，移出暂停。

在「设置 → 功能 → 快捷键」可修改按键。在「设置 → 索引」可调整搜索范围和排除规则。

## 从源码运行

在 Windows 上准备 Rust stable、Visual Studio C++ 构建工具和 Windows SDK，在仓库根目录执行以下命令。

```powershell
cargo run --locked -p nianova-app
cargo build --locked --release -p nianova-app
```

本项目采用 Apache-2.0 协议。
