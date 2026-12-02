# AllPan

一体化网盘客户端 —— 跨平台云存储聚合管理工具

## ✨ 简介

AllPan 是一个基于 Tauri + React + TypeScript 构建的桌面应用，把阿里云盘、百度网盘、115、123、夸克、迅雷、天翼云盘、中国移动云盘、蓝奏云、WebDAV、OneDrive、Google Drive、Dropbox、Box 等多个网盘账号聚合到同一个界面里管理，无需在各家客户端之间来回切换。除了基础的文件浏览/上传/下载外，还支持跨盘直传、容量用量分析、剪贴板分享链接识别等进阶能力。

## 🎯 功能特性

| 模块 | 说明 |
| --- | --- |
| 📂 多网盘聚合 | 阿里云盘、百度网盘、115/123 网盘、夸克/UC、迅雷、天翼、中国移动云盘、蓝奏云、OneDrive、Google Drive、Dropbox、Box、WebDAV 等，统一界面管理 |
| 🔄 跨盘转存 | 网盘与网盘之间直接转存文件，支持本地暂存中转、秒传命中、断点续传 |
| 📊 容量中心 | 按文件类型统计各网盘容量占用，自动列出 Top 50 大文件辅助清理 |
| 📋 剪贴板识别 | 轮询系统剪贴板，自动识别网盘分享链接并提示一键转存 |
| 🔗 分享中心 | 集中管理和查看已创建的分享链接 |
| 🔁 同步 | 文件/文件夹同步任务管理 |
| ⌘ 命令面板 | 键盘快捷操作入口，快速跳转各功能页面 |
| 🎨 主题 | 明暗主题切换 |

## 🚀 使用

前往 [Releases](https://github.com/Technicalflight/AllPan/releases) 下载对应平台的安装包安装运行；首次使用时在设置里添加网盘账号（扫码登录 / Cookie / OAuth，视具体网盘而定），即可开始管理文件。

> 当前以 Windows 为主要验证平台。

## 🛠️ 开发

前置要求：Node.js / pnpm、Rust（edition 2024，MSVC 工具链）。

```bash
pnpm install          # 安装前端依赖
pnpm tauri dev        # 本地开发（前端热更新 + Rust 增量编译）

pnpm build            # 前端类型检查 + 构建
pnpm tauri build      # 产出安装包
```

## 📁 文件结构

```
allpan/
├── src/                  React 19 + TypeScript 前端（Vite）
│   └── components/       aggregate(容量中心) / files / transfers / share / sync / settings ...
├── src-tauri/            Rust 后端（Tauri 2）
│   └── src/drive/        各网盘驱动实现（alipan / baidu / pan115 / pan123 / quark / xunlei / webdav ...）
└── LICENSE
```

## 📄 许可证 / License

本项目基于 [GNU Affero General Public License v3.0（AGPL-3.0）](./LICENSE) 协议开源。

- 你可以自由使用、学习、修改和分发本项目，但须完整遵循 AGPL-3.0 的全部条款，包括通过网络提供服务时也须向使用者开放源代码的义务；
- ⚠️ **商用需授权**：任何商业用途（包括但不限于将本项目或其衍生作品集成到商业产品、商业服务、SaaS、付费工具中，或基于其开展商业经营活动）必须事先获得作者书面授权；
- 如需商业授权，请通过 [GitHub Issues](https://github.com/Technicalflight/AllPan/issues) 联系作者洽谈。

## 🤝 贡献 / 安全 / 行为准则

- 提交 Issue / PR 前请先阅读 [CONTRIBUTING.md](./CONTRIBUTING.md)
- 安全问题请参阅 [SECURITY.md](./SECURITY.md) 的披露流程
- 参与本项目请遵守 [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)
