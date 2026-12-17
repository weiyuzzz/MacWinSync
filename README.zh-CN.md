<p align="center">
  <img src="apps/desktop/src/logo.png" width="96" alt="MacWinSync logo">
</p>

<h1 align="center">MacWinSync</h1>

<p align="center"><strong>两台电脑，一个工作流。</strong></p>
<p align="center">在 Mac 上复制文字或截图，在 Windows 上粘贴，反过来也可以。<br>在局域网内同步一个共享文件夹，无需云端、独立服务器或账号。</p>

<p align="center">
  <a href="https://github.com/weiyuzzz/MacWinSync/releases/latest"><img src="https://img.shields.io/github/v/release/weiyuzzz/MacWinSync?style=flat-square" alt="Release"></a>
  <a href="https://github.com/weiyuzzz/MacWinSync/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/weiyuzzz/MacWinSync/ci.yml?branch=main&amp;style=flat-square&amp;label=CI" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/weiyuzzz/MacWinSync?style=flat-square" alt="License"></a>
  <img src="https://img.shields.io/badge/macOS-11%2B-333333?style=flat-square&amp;logo=apple&amp;logoColor=white" alt="macOS 11+">
  <img src="https://img.shields.io/badge/Windows-x64-0078D4?style=flat-square" alt="Windows x64">
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>
<p align="center">
  <a href="https://github.com/weiyuzzz/MacWinSync/releases/latest"><strong>下载安装</strong></a> ·
  <a href="docs/USER_GUIDE.md">使用指南</a> ·
  <a href="CHANGELOG.md">更新日志</a> ·
  <a href="https://github.com/weiyuzzz/MacWinSync/issues">反馈</a>
</p>

<p align="center">
  <img src="docs/assets/overview.webp" width="820" alt="MacWinSync 概览与在线设备">
</p>
<p align="center"><sub>Windows 实际运行界面 · Mac 在线 · 隐私信息已遮挡</sub></p>

## 下载安装

前往 [最新版本](https://github.com/weiyuzzz/MacWinSync/releases/latest)，选择对应系统的安装包。

| 平台 | 安装包 |
| --- | --- |
| macOS 11+（Apple Silicon 与 Intel） | 通用 `.dmg` |
| Windows（x64） | `-setup.exe` |

当前安装包尚未签名，请先核对发布页的 `SHA256SUMS.txt`。参见[安装及安全说明](docs/USER_GUIDE.md#installation)。下载无需 GitHub 账号。

## 快速开始

1. 在两台电脑上安装 MacWinSync，并连接同一局域网。
2. 在一台电脑的首次设置向导中选择 **显示配对码**，或在托盘选择 **Allow pairing for 60s**。
3. 在另一台电脑上选择附近设备，输入对方的六位配对码。找不到设备时可手动输入 IP。使用 v0.6.0 时，请从 **设备 → 添加设备** 进入。
4. 核对指纹后，复制一行文字，在另一台电脑的文本编辑器中粘贴。

[v0.7.0 开发版](https://github.com/weiyuzzz/MacWinSync/issues/56) 新增首次配对向导、复制示例和剪贴板与文件同步的独立暂停开关。上方稳定版下载仍为 v0.6.0。

默认同步路径：macOS 为 `~/MacWinSync`，Windows 为 `~/Documents/MacWinSync`。

## v0.9.0 开发版预览

在应用内按 **Cmd/Ctrl+K** 搜索设备、最近传输和剪贴板历史。在设置中配置项目目录映射，按 **Cmd/Ctrl+Shift+P** 预览路径转换，普通粘贴保持原文。[从源码安装 mws，向指定设备发送 Git 差异](docs/DEVELOPER_WORKFLOW.md)。

## v0.8.0 开发版预览

在两台电脑的 **文件同步** 页面互选设备。从 Finder 或资源管理器复制文件，点击 **发送剪贴板**。如需复制后直接发送，可开启 **自动发送复制的文件**。概览和文件同步页显示进度条，等对方确认保存后再粘贴。

每批最多 32 MiB、256 个条目。独立收件箱中的副本需要手动清理。以上功能仅在开发分支中提供。[进度条预览](docs/ui/visual-tests/18-progress-dark-zh-600.png) · [跟踪进度](https://github.com/weiyuzzz/MacWinSync/issues/57)

## 功能

- **剪贴板同步**：在已配对的设备之间同步文字与图片（PNG，最大 2 MiB）。
- **文件夹同步**：双向同步修改及删除，保留冲突编辑的副本。
- **本地剪贴板历史**：恢复近期记录，历史数据库不在设备间共享。
- **设备直连**：局域网发现、记住设备地址，并支持 Tailscale。
- **隐私保护**：六位数配对码、设备证书指纹固定与 TLS 1.3 加密。
- **后台运行**：托盘控制、暂停/恢复同步、可选开机自启。

同步开启时，剪贴板内容（包括敏感信息）可能发送到已配对设备。复制敏感信息前请暂停同步。删除操作会同步，不能将同步文件夹当作备份。

## 软件界面

| 设备管理 | 文件同步 |
| --- | --- |
| <img src="docs/assets/devices.webp" alt="设备管理界面"> | <img src="docs/assets/file-sync.webp" alt="文件同步界面"> |

更多界面见[使用指南](docs/USER_GUIDE.md#screenshots)。

## 文档

| | |
| --- | --- |
| [使用指南](docs/USER_GUIDE.md) | 安装、配对和使用 |
| [故障排查](docs/TROUBLESHOOTING.md) | 发现设备、连接及日志 |
| [技术架构](DESIGN.md) | 通信协议与同步引擎 |
| [开发指南](docs/DEVELOPMENT.md) | 源码构建与测试 |
| [验收记录](docs/ACCEPTANCE.md) | 实机验证状态 |
| [安全政策](SECURITY.md) | 安全漏洞报告 |
| [贡献指南](CONTRIBUTING.md) | 参与项目开发 |

## 开源协议

[MIT](LICENSE)。项目受到 [LocalSend](https://github.com/localsend/localsend) 与 [KDE Connect](https://kdeconnect.kde.org/) 的启发，未复制上述项目的代码或界面。
