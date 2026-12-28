# MacWinSync 项目协作说明

## MacWinSync macOS 签名（所有后续版本）

- 发布或交付的 Mac 应用必须使用同一张 MacWinSync Release Signing 自签名证书，保持应用标识 `com.macwinsync.app`。禁止临时签名、改标识、每次新建证书或跳过校验。缺少原证书时停止交付并说明原因。
- 从已审查且包含这套流程的提交创建新版本标签。使用 Release 工作流，按顺序执行 `scripts/sign-macos.sh`、`scripts/package-macos.sh`，用 `scripts/verify-macos.sh` 核对各架构、证书 SHA-256 和指定要求。校验实际 DMG 和更新包内的应用。普通 CI 只用于编译测试。
- 签名后不可修改包内容。在线更新包另需 Tauri 版本签名。严禁将私钥、P12 或密码写入仓库、日志或构建产物。不得自行轮换证书或修改固定指纹。
- 详见 [发布说明](docs/RELEASE.md)。升级验证保留原有授权，先后验证两个真实版本，不要重置系统权限。

进行任何桌面 UI 修改前，阅读并遵守 [.agents/skills/desktop-ui/SKILL.md](.agents/skills/desktop-ui/SKILL.md)。工程契约以 [DESIGN.md](DESIGN.md) 为准，产品界面规范和验收记录存放在 [docs/ui](docs/ui)。

<!-- frontend-design-workflow:start -->
## Frontend UI/UX workflow

- For frontend work, inspect the product/user task and read existing `DESIGN.md` and `PRODUCT.md`; project decisions take precedence over general skill advice. Capture real product references or user-provided screenshots before choosing a distinct visual direction.
- Route intentionally: `$ui-ux-pro-max` for product analysis, design research, and design-system recommendations; `$design-taste-frontend` for art direction, layout, and visual concepts; `$impeccable` for critique, AI-pattern cleanup, accessibility/responsive review, and polish; `$playwright-interactive` for browser interaction, desktop/mobile viewport checks, and screenshots. Invoke only the skills needed for each phase.
- Preserve existing product behavior. Avoid gradients, glass effects, excessive rounding, decorative icons, nested cards, excess shadows, and pointless motion unless the product purpose and approved design direction call for them. Favor hierarchy, typography, spacing, useful density, consistent components, accessibility, and responsive layouts. Do not reuse one visual template across unrelated products.
- Before calling frontend work complete: launch the real app; inspect desktop and mobile screenshots and important interactive states in a browser; review with Impeccable; iterate on observed findings; check functionality, responsive behavior, accessibility, and visual quality. Do not claim completion from code checks alone. Record evidence/screenshots under `visual-tests/` when the project uses that convention.
- Do not enable or trust hooks automatically. Review hook source and required permissions first, then get the user's explicit approval before enabling a hook.
<!-- frontend-design-workflow:end -->
