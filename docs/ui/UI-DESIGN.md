# MacWinSync 桌面 UI

MacWinSync 面向在 Mac 和 Windows 间切换的用户。开窗先看同步能否工作，再执行暂停、打开目录或检查配对等短任务。视觉重心是本机、双向连接和已配对设备组成的拓扑，实线和虚线与文字状态配合使用。

## 信息架构

| 页面 | 主要任务 | 次级入口 |
| --- | --- | --- |
| 概览 | 判断同步状态，暂停或恢复，打开目录，添加设备 | 剪贴板、文件同步 |
| 设备 | 核对本机、已配对设备和局域网发现 | 配对向导、身份详情、移除确认 |
| 文件同步 | 查看目录和会话传输情况，处理文件夹问题 | 系统目录选择、手动输入路径、诊断 |
| 剪贴板 | 搜索和复制本机历史，查阅图片 | 图片预览、清空确认、隐私设置 |
| 设置 | 配置开机启动、主题、语言和同步 | 隐私与安全、身份、诊断与日志、关于 |

只把连接状态、必要的异常和真实最近活动放在概览。文件页把本机已发送和远端已确认保存分开。日志以时间、等级与事件列表展示，保留原消息。关于页展示后端版本、MIT 许可证与仓库地址。

180px 导航在 720px 及以下收为图标栏。内容区负责滚动。窗口默认 900×620，最小 600×500，原生边框和系统托盘继续由 Tauri 管理。浏览器另以 390px 验证缩放边界。

参考真实产品页面的交互方向，包括 LocalSend 的附近设备流程、Raycast 的历史检索、Linear 的常驻导航和 Fluent 的分层间距。连接图、图标与控件样式采用项目自身的实现。

- [LocalSend](https://localsend.org/)
- [Raycast Clipboard History](https://www.raycast.com/core-features/clipboard-history)
- [Linear](https://linear.app/)
- [Fluent 2 Layout](https://fluent2.microsoft.design/layout)
- [Apple HIG Sidebars](https://developer.apple.com/design/human-interface-guidelines/sidebars)
