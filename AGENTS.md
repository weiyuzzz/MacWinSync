# MacWinSync 项目协作说明

进行任何桌面 UI 修改前，阅读并遵守 [.agents/skills/desktop-ui/SKILL.md](.agents/skills/desktop-ui/SKILL.md)。工程契约以 [DESIGN.md](DESIGN.md) 为准，产品界面规范和验收记录存放在 [docs/ui](docs/ui)。

<!-- frontend-design-workflow:start -->
## Frontend UI/UX workflow

- For frontend work, inspect the product/user task and read existing `DESIGN.md` and `PRODUCT.md`; project decisions take precedence over general skill advice. Capture real product references or user-provided screenshots before choosing a distinct visual direction.
- Route intentionally: `$ui-ux-pro-max` for product analysis, design research, and design-system recommendations; `$design-taste-frontend` for art direction, layout, and visual concepts; `$impeccable` for critique, AI-pattern cleanup, accessibility/responsive review, and polish; `$playwright-interactive` for browser interaction, desktop/mobile viewport checks, and screenshots. Invoke only the skills needed for each phase.
- Preserve existing product behavior. Avoid gradients, glass effects, excessive rounding, decorative icons, nested cards, excess shadows, and pointless motion unless the product purpose and approved design direction call for them. Favor hierarchy, typography, spacing, useful density, consistent components, accessibility, and responsive layouts. Do not reuse one visual template across unrelated products.
- Before calling frontend work complete: launch the real app; inspect desktop and mobile screenshots and important interactive states in a browser; review with Impeccable; iterate on observed findings; check functionality, responsive behavior, accessibility, and visual quality. Do not claim completion from code checks alone. Record evidence/screenshots under `visual-tests/` when the project uses that convention.
- Do not enable or trust hooks automatically. Review hook source and required permissions first, then get the user's explicit approval before enabling a hook.
<!-- frontend-design-workflow:end -->
