# KakaView

Windows 上的原生看图与设计文件查看器。基于 Rust + eframe / egui + OpenGL 自绘界面，追求轻量、低占用与快速响应，支持常见图片、动图、相机 RAW，以及 PSD / PSB / AI / PDF / EPS 设计文档预览。

项目仓库：<https://github.com/kkya11/KakaView>

## 下载安装

前往 [Releases](https://github.com/kkya11/KakaView/releases/latest) 下载最新版本：

- **安装程序（推荐）**：下载 `KakaView-Setup-<版本>.exe` 双击安装。
  - 默认安装到 `%LOCALAPPDATA%\Programs\KakaView`，安装程序本身不需要管理员权限。
  - 自动创建桌面与开始菜单快捷方式，注册“打开方式”和右键“用 KakaView 查看”菜单（不会强行篡改系统默认看图软件，也不会在启动时偷偷重新注册全部格式）。
  - 可按格式自选接管范围：右上角「…」→「文件关联与打开方式」（或「设置 → 系统集成」）提供 13 组格式开关。「本软件内」控制浏览文件夹时是否加载该格式（取消勾选时若它当前默认由 KakaView 打开，会自动解除其默认关联）；「右键打开方式」控制是否出现在右键「打开方式」中。点击「选择软件…」可用系统窗口临时选其它软件打开；设为系统默认应用需在 Windows「默认应用」设置页亲自确认（Windows 10/11 限制软件直接修改默认关联）。
  - 安装时默认勾选「启用资源管理器缩略图」，仅这一项会请求一次 UAC 管理员授权，也可稍后在设置里开关。
  - 通过 Windows「设置 → 应用 → 安装的应用」或开始菜单「卸载 KakaView」卸载。
- **绿色便携包**：下载 `KakaView-<版本>.zip`，完整解压到非系统目录后运行 `kakaview.exe`。
  - 解压目录里的 `install-KakaView.bat` / `uninstall-KakaView.bat` 提供便携模式的安装与卸载。
  - 请不要只单独拷走 `kakaview.exe`：PDF / 新版 AI 预览依赖同目录下的 `assets\pdfium.dll`，示例图与第三方声明也在 `assets` 文件夹中。

### 自动更新

软件默认在启动时从本仓库的 GitHub Releases 自动检查新版本。发现新版本时会提示你，点击下载后会校验 SHA-256 与文件大小，确认无误后即可一键安装：安装器会自动关闭运行中的 KakaView、覆盖原安装目录并重新打开软件，个人设置与收藏保持不变。你可以在「设置 → 更新」里关闭启动时自动检查，或随时手动点击「检查更新…」。

- **安装版**：沿用当前安装目录静默覆盖更新。
- **绿色便携包**：直接解压在哪就原地更新到哪（若目录需要管理员写权限，安装器会弹出一次系统授权提示；若同一台电脑已经在别处装过安装版，则会更新已有的安装版目录）。
- **旧版本升级到 1.0.4**：1.0.3 及更早版本的更新器在中文路径下重新打开软件时可能弹出一次「找不到文件」的报错，这是旧版自身的问题；点击「确定」关掉报错，再手动双击桌面图标打开即可，打开后已是新版本，之后再升级就不会再出现。
- **升级到 1.0.6**：大幅瘦身提速（安装包减半、Ghostscript 改为按需下载）、修复切图白屏闪烁、原像素缓存改为放大时才加载并按内存比例 LRU 淘汰、解决看图时图片被外部软件覆盖保存提示占用的问题。已在用旧版的用户直接点「检查更新」即可一键升级（若软件提示升级前需要关闭程序属正常现象，安装器会自动完成并重新打开）。

## 支持的格式

| 格式 | 说明 |
|---|---|
| JPG / PNG / GIF（含动图）/ BMP / WebP（含动图）/ TIFF（含多页）/ ICO / SVG / TGA / QOI / HDR / EXR / DDS / PNM 等 | 程序内置解码 |
| PSD / PSB | 内置解码，合并图流式行读取与分块高清预览；未保存合并图的文件直接秒开内嵌预览（按 `P` 可在 Photoshop 打开原图） |
| PDF / 新版 AI | 内置 `pdfium.dll` 多页瓦片渲染，支持加密 PDF 密码输入、放大高清重渲染 |
| 老版 AI / EPS | 首次打开时如未安装预览组件，界面会提示一键点击「下载预览组件」：后台从 Artifex 官方发布地址（及 GitHub 官方 7-Zip）下载并自动校验 SHA-256，安装到用户目录 `%LOCALAPPDATA%\KakaView\runtime\gs`，无需管理员权限、无需重启软件。默认安装包 / 便携包不再内置 Ghostscript（安装包约 14 MB，便携压缩包约 17 MB，解压后约 37 MB） |
| 相机 RAW（CR2/CR3/NEF/ARW/DNG 等）、HEIC / HEIF / AVIF | 依赖 Windows 系统已安装的 WIC 解码扩展（可从微软商店安装 Raw Image Extension、HEIF Image Extensions、AV1 Video Extension） |
| 资源管理器缩略图 | 支持 PSD / PSB / AI / PDF / EPS / SVG / TIFF（缩略图左下角带格式角标以区分格式，Windows 文件流与文件路径两种加载方式均生效；由独立组件 `kakaview_thumb.dll` 提供，需管理员权限注册到系统；其中 EPS / 老版 AI 缩略图在安装 Ghostscript 预览组件后显示） |

## 常用快捷键

| 操作 | 按键 |
|---|---|
| 打开文件 / 文件夹 | `Ctrl+O`，或直接拖入窗口、`Ctrl+V` 粘贴 |
| 上一张 / 下一张 | `←` / `→`（多页 PDF 内先翻页，页尾再切文件；`Ctrl+→` / `Ctrl+←` 强制切文件） |
| 文档内翻页 / 跳页 | `PageUp` / `PageDown`；`G` 输入页码跳转（跳页输入时自动屏蔽中文输入法避免误上屏） |
| 首页 / 末页 | `Home` / `End` |
| 缩放 | 滚轮；`+` / `−`；`0` 或 `F` 适应窗口；`1` 实际大小 100% |
| 1:1 实际大小 | 双击图片：以双击处为中心放大到 100%，再次双击恢复适应窗口 |
| 平移 | 左键拖动，或按住空格 / 右键 / 中键拖动 |
| 拎起图片（拖进 PS 或桌面） | 平移优先下按住不动约 0.4 秒再拖 |
| 锁定缩放 | `Ctrl+K` |
| 鹰眼导航 | `Ctrl+B` |
| 旋转 / 翻转 | `R` 右旋 / `L`（或 `Shift+R`）左旋；`H` / `V` 水平或垂直翻转 |
| 保存旋转到原文件 | `S`（限静态 JPG/PNG/BMP/WebP；保留 EXIF/GPS/ICC，可 `Ctrl+Z` 撤销） |
| 导出图片 | `Ctrl+S` 导出 PNG；`Ctrl+Shift+S` 导出 JPG；菜单支持 WebP、批量导出 |
| 缩略图 / 信息面板 | `B` 或 `Ctrl+T` / `I`；`Ctrl+Shift+F` 打开缩略图并聚焦搜索 |
| 多选与批量操作 | 缩略图 `Ctrl` 点选、`Shift` 范围选、`Ctrl+A` 全选；支持批量收藏、导出、删除 |
| 收藏 | `Ctrl+D` |
| 删除与撤销 | `Delete` 移入回收站；`Ctrl+Z` 撤销删除、重命名或覆盖保存 |
| 重命名 / 刷新列表 | `F2` / `Ctrl+R` |
| 复制图片 / 路径 / 文件 | `Ctrl+C` 复制图片；`Ctrl+Shift+C` 复制路径；右键菜单可复制文件本体 |
| 在 Photoshop 中打开 | `P`（可用环境变量 `KAKAVIEW_PHOTOSHOP_EXE` 指定 `Photoshop.exe` 路径） |
| 在新窗口打开 | `N` 或右键菜单「在新窗口打开」 |
| 全屏 / 纯净看图 | `F11` 或 `Enter` / `Shift+H` |
| 幻灯片放映 | `F5`（`Esc` 停止） |
| 全部快捷键帮助 | `/` 或 `?` 或 `F1` |

`Esc` 逐层退出：关闭弹窗/菜单 → 退出文字输入 → 停止放映 → 退出纯净/全屏 → 收起侧栏面板 → 关闭窗口（可在设置改为返回首页）。

## 已知限制

- 界面目前仅提供简体中文，暂无多语言切换。
- PSD / PSB 只预览合并图以保持轻量与低内存占用，不提供图层面板；Photoshop 未勾选「最大兼容性」保存的文件合并区只是占位空白，程序会直接显示内嵌 JPEG 预览，需要查看分层效果请按 `P` 用 Photoshop 打开原图。
- ICC 色彩管理目前仅对嵌入的 RGB profile 自动转换到 sRGB；CMYK / 灰度印刷配置文件暂不做自动转换。
- JPG 旋转保存回原文件采用高质量重编码（质量 98%）并保留原 EXIF/GPS/ICC，未使用无损 jpegtran 旋转；覆盖前会自动备份，可用 `Ctrl+Z` 撤销。
- 相机 RAW 与 HEIC / AVIF 依赖系统 WIC 解码扩展，未安装对应扩展的系统可能无法解码。

## 从源码构建

### 环境要求

- Windows 10 / 11（64 位）
- Rust 工具链（edition 2024，建议通过 [rustup](https://rustup.rs/) 安装 stable）
- 打包安装程序需要额外安装 Inno Setup 6：`winget install --id JRSoftware.InnoSetup --exact --scope user`

### 编译与运行

```powershell
cargo build --release --bin kakaview
cargo run --release
```

### 打包

```powershell
# 生成绿色便携包 dist\KakaView-<版本>.zip 与暂存目录 dist\KakaView\
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package.ps1

# 在便携包基础上生成 Inno Setup 安装程序 dist\KakaView-Setup-<版本>.exe 与更新清单 dist\latest.json
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package-installer.ps1
```

打包脚本会自动处理第三方运行时依赖：
- 如果 `assets\pdfium.dll` 不存在，脚本会自动从官方发布页（`bblanchon/pdfium-binaries`）下载 PDFium，解压缓存在 `dist\.deps\`（不进 Git，使用系统自带 `tar.exe` 解包），不会修改 `assets\` 目录内容。
- Ghostscript 不再随安装包 / 便携包分发，打包也不需要 7-Zip，即使本机没有 `assets\gs` 也能正常打包；老版 AI / EPS 预览组件由用户在软件内按需下载。打包安装程序唯一需要的额外工具仍是 Inno Setup 6。
- 打包时会嵌入应用图标、版本信息和 DPI 清单，并核对所有许可证文件与第三方声明。

## 测试

```powershell
# 编译检查（要求 0 警告）与全部单元测试
cargo check --all-targets
cargo test --all-targets

# 1:1 像素精确度端到端回归（需 Python 3 + Pillow + numpy；运行时会弹出真实窗口，期间请勿切换窗口焦点）
cargo build --release --bin kakaview
python -X utf8 qa-shots/verify_1to1_e2e.py
python -X utf8 qa-shots/verify_1to1_stress.py

# 多格式混合目录快速切图防卡死 / 内存压力回归（仅需 Python 3 标准库，默认使用隔离配置）
python -X utf8 qa-shots/verify_mixed_rapid.py
```

如需指定测试用的大图样本，可设置环境变量 `KAKAVIEW_TEST_BIG_PNG` 指向一张大尺寸 PNG；未设置时测试脚本会自动生成合成大图。被测程序路径可用 `KAKAVIEW_EXE` 指定。

## 目录结构

| 路径 | 内容 |
|---|---|
| `src\` | 主程序源码（`main.rs` 主循环与画布交互，`state.rs` 状态管理，`view_engine.rs` 瓦片调度与纹理缓存，`decode.rs` 解码等） |
| `src\updater.rs` | 应用内检查更新、下载、SHA-256 校验与安装重启 |
| `shell-thumb\` | 资源管理器缩略图 COM 组件（独立 workspace 成员，产物为 `kakaview_thumb.dll`） |
| `assets\` | 字体、图标、应用图标、AI procset、示例图与第三方许可证文本 |
| `installer\` | Inno Setup 安装脚本 `kakaview.iss` 与简体中文语言文件 |
| `scripts\` | `package.ps1`（便携包打包）与 `package-installer.ps1`（安装程序与更新清单生成） |
| `qa-shots\` | 截图与 1:1 像素回归测试脚本 |

## 参与贡献

欢迎提交 Issue 反馈问题或提出建议。如果要提交代码改动，请先阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 开源许可与第三方组件

- KakaView 自有源码采用 [MIT License](LICENSE) 开源。
- 第三方组件许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)：其中 Ghostscript 为可选按需下载组件，采用 **GNU AGPLv3**（作为独立子进程调用，其许可条款独立于 KakaView 的 MIT 许可）；PDFium 采用 BSD-3-Clause；Inter 与 Noto Sans SC 字体采用 SIL OFL 1.1；Lucide 图标采用 ISC 许可。
