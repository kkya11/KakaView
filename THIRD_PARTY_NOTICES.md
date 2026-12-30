# Third-party notices (第三方组件声明)

KakaView 自有源代码基于 MIT License 开源（见 `LICENSE`）。安装包中附带的第三方组件保留其各自许可证，MIT 许可不改变这些组件的许可条款。完整许可证文本同时收录在安装目录的 `licenses/` 目录、`assets/` 目录及 `assets/gs/` 目录中。

## Ghostscript 10.08.1

安装包在 `assets/gs/` 中附带便携版 Ghostscript 运行时，仅用于在独立子进程中渲染老版 AI 与 EPS 文件。Ghostscript 采用 **GNU Affero General Public License v3.0 (AGPLv3)** 许可，完整许可文本见 `assets/gs/COPYING.txt`。

本运行时基于 Ghostscript 10.08.1，仅为减小体积移除了部分非必要字体（如 `gsdll64.dll` ROM 内已内置的重复 DroidSansFallback 字体）及非 Windows 渲染所需的打印驱动配置，未修改任何 C 源代码。对应版本的完整源代码 `ghostscript-10.08.1.tar.gz` 可从 Artifex 官方发布页获取：
- https://github.com/ArtifexSoftware/ghostpdl-downloads/releases/tag/gs10081
- https://github.com/ArtifexSoftware/ghostpdl
- https://ghostscript.com/releases/gsdnld.html

## PDFium 与 pdfium-render

- 内置的 `assets/pdfium.dll` 用于 PDF 与新版 AI 渲染（来自 `bblanchon/pdfium-binaries` 预编译包，版本对应 Chromium 7543）。PDFium 主体采用 BSD-3-Clause 许可，声明见 `assets/LICENSE-PDFium.txt`；PDFium 内部集成的 FreeType、libpng、libjpeg-turbo、zlib、Little CMS、ICU、Abseil、libopenjpeg 等开源组件的许可文本可在上游预编译包的 `licenses/` 目录查阅：https://github.com/bblanchon/pdfium-binaries/releases/tag/chromium/7543 ，上游源码树：https://pdfium.googlesource.com/pdfium 。
- Rust 绑定库 `pdfium-render` 由 Alastair Carey 以 `MIT OR Apache-2.0` 授权（本软件选用 MIT），声明文本见 `licenses/LICENSE-pdfium-render.txt`（上游：https://github.com/ajrcarey/pdfium-render ）。

## 字体

- Inter 字体：SIL Open Font License 1.1，文本见 `licenses/LICENSE-Inter.txt`。
- Noto Sans SC 字体：SIL Open Font License 1.1，文本见 `licenses/OFL-Noto-Sans-SC.txt`。

## 图标

- Lucide 图标：ISC 许可，文本见 `licenses/LICENSE-Lucide.txt`。

## Rust 依赖库

本软件使用 eframe / egui、image、windows-rs、winreg、serde、serde_json、rfd、natord、rust-motion-psd、resvg、arboard、kamadak-exif、png、flate2、raw-window-handle 等 Rust 开源库（许可主要为 MIT / Apache-2.0 / ISC 等），各库完整版权与许可文本见其上游项目仓库与 crates.io 页面。

## 内置示例图片

`assets/samples.json` 中列出的示例照片来自 Wikimedia Commons，其中三张为 CC0 公有领域授权，一张为 CC BY-SA 4.0 授权，具体出处 URL 与许可标识见 `assets/samples.json`。

