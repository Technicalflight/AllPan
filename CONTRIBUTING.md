# 贡献指南

感谢你对 AllPan 的关注！

## 提交 Issue

- 报告 Bug 前请先搜索是否已有相同 Issue
- 请提供复现步骤、系统环境（OS / 版本）、日志或截图等信息

## 提交 Pull Request

1. Fork 本仓库并新建分支（`git checkout -b feature/xxx`）
2. 保持提交信息清晰，遵循项目现有代码风格
3. 前端代码运行 `pnpm build`（包含 `tsc` 类型检查）确保无错误
4. 后端代码运行 `cargo build` / `cargo clippy` 确保无警告
5. 提交 PR 并描述改动内容和动机

## 代码规范

- TypeScript / React：遵循现有 ESLint / Prettier 配置（如有）
- Rust：遵循 `rustfmt` 默认格式

## 新增网盘驱动

如果你想为 AllPan 添加新的网盘支持，请参考 `src-tauri/src/drive/` 目录下现有驱动的实现方式（如 `pan123.rs`、`webdav.rs`），保持接口一致性。

## 行为准则

参与本项目的所有互动需遵守 [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)。
