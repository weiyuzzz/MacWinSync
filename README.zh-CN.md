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

新版 Mac 应用使用固定自签名证书，以便升级时保留授权。两端安装包均无发行商认证，安装前请核对发布页的 `SHA256SUMS.txt`。参见[安装及安全说明](docs/USER_GUIDE.md#installation)。下载无需 GitHub 账号。

### 在线升级

1.0.0 及更早版本需手动安装一次 [1.0.1](https://github.com/weiyuzzz/MacWinSync/releases/tag/v1.0.1)。之后在 **设置 → 检查更新** 中查看 GitHub 上的最新正式版。也可以在 **设置 → 关于** 开启启动时检查，默认关闭。检查时不会上传同步内容。

请先等待文件传输结束并停止键鼠共享，再点 **下载并安装 → 安装并重启**。应用会验证更新包签名和版本。Windows 可能要求管理员确认。Mac 请从“应用程序”目录运行，避免从只读磁盘映像启动。

## 快速开始

1. 在两台电脑上安装 MacWinSync，并连接同一局域网。
2. 一台电脑点 **添加设备 → 显示配对码**，或在托盘选择 **Allow pairing for 60s**。
3. 另一台点 **添加设备**，核对设备名称，输入六位码后按回车。未发现设备时可手动输入 IP。配对后核对两端证书指纹。
4. 在一台电脑复制，在另一台电脑粘贴；也可将文件放入同步文件夹。

默认同步路径：macOS 为 `~/MacWinSync`，Windows 为 `~/Documents/MacWinSync`。

## [v1.0.0 键鼠共享与文件互传](https://github.com/weiyuzzz/MacWinSync/releases/tag/v1.0.0)

两台设备需使用同一版构建，已发布的 beta.3 不包含这些改动。先完成配对，按系统提示给 MacWinSync 授予辅助功能和输入监控权限。任一端都能发起控制，对端核对指纹并确认。控制时按 F12 结束。

在“设备 → 屏幕排列与权限”中配置单个受信设备。接收方选“始终允许此设备控制本机”，发起方选“启动时自动控制此设备”，两端开启登录自启。文件互传需另外开启。支持拖到窗口或边缘投放区发送文件。[使用说明与双机测试](docs/INPUT-SHARING.md)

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
