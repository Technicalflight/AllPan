# AllPan

统一网盘客户端 —— 基于 Tauri + React + TypeScript 构建的跨平台云存储管理工具

## 简介

AllPan 是一个使用 Rust（Tauri）+ React + TypeScript 开发的桌面应用，旨在将多个国内外主流云存储网盘整合到同一个界面中管理文件，无需在多个网盘客户端之间切换。

## 支持的网盘

- 阿里云盘（alipan）
- 百度网盘（baidu）
- 115 网盘（pan115）
- 123 云盘（pan123）
- 夸克网盘 / UC 网盘（quark）
- 迅雷网盘（xunlei）
- 天翼云盘（tianyi）
- 中国移动云盘 / 和彩云（c139）
- 蓝奏云（lanzou）
- 广雅网盘（guangya）
- OneDrive
- Google Drive
- Dropbox
- Box
- WebDAV（支持任意兼容 WebDAV 协议的网盘）

## 技术栈

- 前端：React 19 + TypeScript + Tailwind CSS 4 + Vite
- 后端：Rust + Tauri 2
- UI：shadcn/ui、lucide-react

## 开发

### 环境要求

- Node.js / pnpm
- Rust（edition 2024）

### 启动开发环境

```bash
pnpm install
pnpm tauri dev
```

### 构建

```bash
pnpm tauri build
```

## 许可证

本项目基于 [GNU Affero General Public License v3.0（AGPL-3.0）](./LICENSE) 开源。

## 贡献

欢迎提交 Issue 和 Pull Request，详见 [CONTRIBUTING.md](./CONTRIBUTING.md)。

## 安全问题

如发现安全漏洞，请参阅 [SECURITY.md](./SECURITY.md) 中的披露流程。

## 行为准则

参与本项目请遵守 [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)。
