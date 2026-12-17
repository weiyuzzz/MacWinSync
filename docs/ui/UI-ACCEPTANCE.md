# UI 验收记录

## 浏览器视觉与交互

基于原版与改版的真实前端代码，使用独立的 Playwright IPC 预览验证。生产应用仅从 Tauri 获取数据。两轮以上逐图检查和修改覆盖导航、连接图、设备、添加设备、配对码、文件同步、历史、设置、隐私、日志、首次启动、离线与服务不可用。实际截图见 [visual-tests](visual-tests)。

| 图片 | 视口与状态 |
| --- | --- |
| [00 改造前](visual-tests/00-before-status.png) | 原版 480×640 视口，完整滚动页 |
| [01 概览](visual-tests/01-overview-light-900.png) · [02 设备](visual-tests/02-devices-light-900.png) | 900×620，浅色，多台设备 |
| [03 添加设备](visual-tests/03-add-device-light-900.png) · [04 配对码](visual-tests/04-pairing-code-light-900.png) | 900×620，浅色弹窗 |
| [05 文件](visual-tests/05-files-light-900.png) · [06 剪贴板](visual-tests/06-clipboard-light-900.png) | 900×620，浅色 |
| [07 设置](visual-tests/07-settings-light-900.png) · [08 隐私](visual-tests/08-privacy-light-900.png) · [09 诊断](visual-tests/09-diagnostics-light-900.png) | 900×620，浅色 |
| [10 深色概览](visual-tests/10-overview-dark-zh-600.png) · [12 离线](visual-tests/12-offline-light-600.png) | 600×500，图标导航 |
| [11 首次启动](visual-tests/11-first-run-light-1200.png) | 1200×800，无配对设备 |
| [13 紧凑设置](visual-tests/13-settings-compact-390.png) · [14 服务不可用](visual-tests/14-backend-unavailable-390.png) | 390×650，浏览器额外压力检查 |

视觉迭代解决了连接支线权重、配对按钮的辅助名称、短 IP 披露、窄窗开关尺寸和跨页面残留提示。复核检查标题、主要操作、表单、长文本、可滚动区域、主题状态与图标对齐。

交互测试覆盖启动与导航、托盘事件适配、生成与取消配对码、错误配对码、超时、成功与指纹、设备移除确认、路径表单与模拟目录选择、权限失败、暂停恢复、图片缩略图及预览、搜索与复制、清空历史、设置写入失败回读、日志筛选复制与清除、语言切换与窗口溢出。Cmd/Ctrl+F、Enter 和 Esc 通过浏览器检查。23 组文本与背景配对的最小对比度为浅色 4.53:1、深色 5.93:1。

## 运行结果

| 检查 | 结果 |
| --- | --- |
| 原版和改版 Node 状态 smoke | 通过 |
| macOS arm64 调试构建及嵌入前端构建 | 通过，使用锁定依赖 |
| macOS Rust 桌面单元测试 | 19 通过，包含图片缩略图的尺寸及无效输入测试 |
| Rust 核心定向单元测试 | 212 通过，过滤 28 项钥匙串、存储组与文件系统预期测试 |
| Rust 双端、三端和文件同步集成测试 | 4 通过，使用本地回环 |
| 完整核心单元测试（基线 / 改版） | 227 / 226 通过，13 / 14 失败。失败涉及登录钥匙串授权与当前文件系统的命名行为。核心代码无变更 |
| macOS 原生 UI | 未验收。当前会话系统截图失败，且不继续使用个人登录钥匙串做应用测试 |
| Windows 原生 UI、WebView2、高 DPI、NSIS | 未运行。当前环境无 Windows 主机 |
| 真实 Mac ↔ Windows 配对、睡眠唤醒、安装升级 | 未运行。在隔离测试设备上按 [双端验收](../ACCEPTANCE.md) 执行 |

原生验收时需验证托盘开窗、系统目录选择、登录项、Finder 与 Explorer 路径行为和旧配置升级。远端操作系统、网络 RTT、逐文件进度与传输历史在当前 IPC 中缺失。已知尺寸、队列等待和累加计数保持原始语义。

## 复现

运行 `node scripts/status-smoke.mjs`。视觉脚本只需要开发环境中的 Playwright 和 Chromium。若 Playwright 另行安装，可将 `PLAYWRIGHT_MODULE` 指向其 `index.mjs`。脚本在回环地址启动临时服务，可传入截图目录作为首个参数。将 `MACWINSYNC_BASELINE_DIR` 指向原版 `apps/desktop/src` 可同时重建改造前长图。

```sh
node scripts/preview/visual.mjs
cargo test --locked -p macwinsync-desktop
cargo build --locked -p macwinsync-desktop --features tauri/custom-protocol
```

原生存储回归使用独立 macOS 测试账户或隔离钥匙串。已有版本的核心加密测试会请求固定 `MacWinSync` 服务的钥匙串条目，即使测试数据目录位于临时目录。

## v0.7.0 开发版

Linux Chromium 隔离预览通过配对码取消、手动地址、发现设备预填、模拟配对、示例写入模拟剪贴板、独立暂停、全局恢复及超限提示关闭。截图见[首次启动](visual-tests/11-first-run-light-1200.png)、[首次复制](visual-tests/15-first-copy-600.png)和[设置](visual-tests/07-settings-light-900.png)。原生双机验收见 [ACCEPTANCE.md](../ACCEPTANCE.md) 第 7 节，尚待执行。

## v0.8.0 开发版

Linux Chromium 模拟 IPC 检查已覆盖设备选择、页内快捷键、取消、重试、发送完成与保存回执、收件箱、两种传输方向及窄窗口。预览数据不代表实机吞吐量。

- [整批与逐文件进度](visual-tests/16-handoff-900.png)
- [接收文件和发送目录变更](visual-tests/17-incoming-900.png)
- [中文深色进度条](visual-tests/18-progress-dark-zh-600.png)

原生剪贴板与真实网络场景见 [ACCEPTANCE.md](../ACCEPTANCE.md) 第 8 节。

## Developer workflow · v0.9.0

Chromium fixture evidence covers the [handoff panel](visual-tests/19-handoff-panel.png), [mapping editor](visual-tests/20-path-mappings.png) and [Chinese dark theme](visual-tests/21-panel-dark-zh.png). Native keyboard and clipboard verification remains pending.
