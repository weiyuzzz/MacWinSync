---
name: desktop-ui
description: Design, implement and verify MacWinSync desktop UI, including navigation, sync states, pairing, clipboard history, settings, diagnostics, themes and screenshot acceptance.
---

# MacWinSync 桌面界面

MacWinSync 是 macOS 与 Windows 之间的轻量点对点剪贴板和文件同步工具。打开应用后的首要问题是哪些设备可同步、现在是否暂停、遇到异常时该怎么做。保持原生窗口与系统托盘，优先用紧凑分组、分割线和内容层级组织页面。

## 修改前

- 从仓库根目录阅读 `AGENTS.md`、`DESIGN.md` 和 `docs/ui/UI-DESIGN.md`。查阅 `docs/ui/DESIGN-SYSTEM.md` 获取现有令牌与组件约定，查阅 `docs/ui/UX-FLOWS.md` 理解相关 IPC 契约。
- 检查工作区，保留现有修改。定位命令的实现、返回值和失败分支。同步状态统一通过 `apps/desktop/src/status.mjs` 映射。
- 采用可验证的产品文案。区分 TLS 认证、发现广播和存储保护。配对码和认证指纹使用真实 IPC。文件已发送、对端确认保存和逐文件未知分别表达。历史记录过滤、离线保护、实时同步独立表达。

## 设计与实现

- 左侧持久导航保留概览、设备、文件同步、剪贴板、设置。低频身份和日志信息进入二级页面或详情。输入型弹窗围绕一项任务，支持取消、键盘提交、焦点返回和可恢复错误。
- 复用 `tokens.css` 和原生系统字体。正文 13–14px，辅助文字 12–13px，页面标题 24px。桌面控件约 34px 高。间距用 4 / 8 / 12 / 16 / 24 / 32px，浅深两套颜色。采用统一描边 SVG。
- 用分割线、对齐、字重及留白体现层级。禁止重复圆角卡片、卡片嵌套、大面积渐变、紫蓝渐变、玻璃拟态、霓虹、装饰阴影、胶囊堆叠、Emoji 图标、营销标题和虚构图表。每个页面明确主要操作。
- 独立处理加载、首次启动、在线、离线、重连、暂停、正在同步、错误和未知。只有真实数据支持的状态才使用成功语义。空历史和搜索无结果各自说明恢复路径。破坏性操作要求确认。保留原始诊断记录。
- 保留系统标题栏、系统选择器、鼠标和键盘操作。按平台处理 Cmd/Ctrl，允许粘贴配对码。验证简体中文和英文、长路径、高 DPI、缩放、减少动态效果、清晰焦点与文本状态。图标按钮拥有可读标签，普通文字与底色至少达到 4.5:1。

## 验收

- 先执行 `node scripts/status-smoke.mjs`。编译并按改动运行桌面和核心回归。运行涉及密钥的 macOS 测试前，使用专用测试账户或隔离钥匙串。遇到个人钥匙串授权弹窗时停止该测试。
- 按 `docs/ui/UI-ACCEPTANCE.md` 启动真实应用或隔离预览，实际查看 900×620、600×500、1200×800 与深浅主题的截图。依据截图优化至少一轮后重新捕获。验证操作、Tab 焦点、Enter/Esc 和失败反馈，把所需证据保存到 `docs/ui/visual-tests/`。
- `scripts/preview/` 中的数据只用于开发预览。原生 IPC、托盘、系统目录选择器、真实网络配对和安装升级分别记录实际平台结果。
