<p align="center">
  <img src="apps/desktop/src/logo.png" width="96" alt="MacWinSync logo">
</p>

<h1 align="center">MacWinSync</h1>

<p align="center"><strong>让 Mac 与 Windows 保持同步。</strong></p>
<p align="center">跨平台剪贴板与文件夹同步。无需云端、独立服务器或账号。</p>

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
2. 在其中一台电脑的托盘菜单中选择 **Allow pairing for 60s**，获取六位数配对码。
3. 在另一台电脑的状态窗口中输入前者的 IP 地址与配对码，选择 **Pair**；如出现确认提示，请确认配对。
4. 在一台电脑复制，在另一台电脑粘贴；也可将文件放入同步文件夹。

默认同步路径：macOS 为 `~/MacWinSync`，Windows 为 `~/Documents/MacWinSync`。

## [v0.7.0-beta.3 键鼠共享测试版](https://github.com/weiyuzzz/MacWinSync/releases/tag/v0.7.0-beta.3)

两端都需要使用包含这些改动的构建。已发布的 v0.6.0 不含以下功能。

- 在 Mac 的“设备 → 鼠标与键盘 → 设置”中核对电脑和指纹，选择“允许一次”。在 Windows 上于 60 秒内进入同一页面，设置 Mac 的左右位置并开始控制。Mac 需要在系统设置中授予 MacWinSync 辅助功能权限。
- 左 Ctrl 默认映射为 Command，右 Ctrl 保留为 Control。控制 Mac 时，Windows 光标固定并隐藏。移过相邻边缘或 Windows 控制窗口失焦时，鼠标回到 Windows，连接保留。控制 Mac 时按 F12 或在任一端设备页停止共享可结束会话。
- 同时在线时，支持最大 20 MiB 的 PNG 和最多 32 个已经同步完成的文件引用。大图与文件列表不进入历史和离线队列。同步目录外的文件留在本机。

目前只支持 Windows 控制 Mac，使用两端主屏幕。需要双机实测，详见[验证清单](docs/INPUT-SHARING.md)。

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
