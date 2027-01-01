# 贡献指南

感谢你对 KakaView 的关注！无论是提交 Bug 反馈、功能建议，还是直接提交代码（Pull Request），都非常欢迎。

## 提交 Issue

- 反馈问题时请说明 Windows 版本、KakaView 版本（可在「关于 KakaView」中查看），以及复现步骤。
- 如果与特定图片格式相关，在隐私允许的前提下附上一个能复现问题的示例文件会很有帮助。

## 开发环境

- Windows 10 / 11（64 位）
- Rust stable 工具链（项目使用 Rust 2024 edition）
- 如需打包安装程序，安装 Inno Setup 6

## 代码结构与约定

- 主程序是 `src/main.rs`（crate 根、应用主循环、画布交互与绘制），业务库在 `src/lib.rs` 及各模块中。
- 窗口与界面：`src/window_shell.rs`（无边框窗口、原生消息处理）、`src/ui_chrome.rs`（顶栏）、`src/ui_toolbar.rs`（底部工具栏）、`src/ui_drawers.rs`（抽屉面板）、`src/ui_dialogs.rs`（业务弹窗）、`src/ui_modals.rs`（欢迎页/帮助）、`src/ui_settings.rs`（设置与关于）、`src/theme.rs`（主题色与设计尺寸常量）、`src/widgets.rs`（通用控件）。
- 看图内核与解码：`src/view_engine.rs`（瓦片调度、GPU 纹理缓存、坐标映射）、`src/state.rs`（`ViewerState` 状态与动作分发）、`src/pixel_store.rs`（每图原像素仓库）、`src/paged_image.rs`、`src/region_decoder.rs`、`src/png_stream.rs`、`src/decode.rs`。
- 应用内更新：`src/updater.rs`（同时提供共享的 `pub(crate)` WinHttp 下载与 SHA-256 校验）。启动安装器必须使用 PowerShell `-EncodedCommand`（UTF-16LE）配合环境变量传递中文路径，不要改回 `.cmd` / `.bat`（中文 Windows 按 GBK 读取会导致中文路径乱码）。
- 按需组件：老版 AI / EPS 的 Ghostscript 运行时不随包分发，由 `src/gs_runtime.rs` 负责按需下载、校验、免管理员解压安装到 `%LOCALAPPDATA%\KakaView\runtime\gs`；不要把它重新加回打包脚本或 `RUNTIME_COMPONENTS` 必装清单。原像素仓库（`src/pixel_store.rs`）为按需惰性填充（放大需要原像素瓦片时才启动），淘汰遵循按物理内存比例计算的动态预算与 LRU。
- 资源管理器缩略图组件：`shell-thumb/`（独立 crate，编译产物为 `kakaview_thumb.dll`）。
- 文件关联与安装卸载：`src/assoc.rs`（HKCU 文件关联/右键菜单）、`src/install.rs`（便携模式安装/卸载）、`installer/kakaview.iss`（Inno Setup 安装与卸载）。

编码时请遵循以下原则：

1. **不留编译警告与死代码**：编译器报 unused 时删除确认无用的函数/字段/变量，不要新增 `#[allow(dead_code)]` 或用 `let _ = 变量名;` 掩盖。
2. **UI 与底层职责分离**：弹窗 UI 放在 `ui_*.rs`；文件覆盖、原子替换、重命名放在 `src/file_ops.rs`；注册表关联放在 `src/assoc.rs`。`main.rs` 和 `state.rs` 各保持一个 `impl` 块。
3. **弹窗与快捷键入口统一**：判断是否有模态弹窗统一使用 `KakaViewApp::modal_open()`；新增模态弹窗时同步更新 `EscLayers`、`raw_input_hook` 和 `choose_esc_action`，并运行 `escape_tests` 单元测试。画布快捷键统一走 `ViewerState::handle_shortcuts`。
4. **注意路径 API 的开销**：列表/缓存 key 比较使用 `state::norm_key`（纯字符串处理），不要在 UI 线程循环里对大量路径调用 `state::normalize_path`（内部会做磁盘 `canonicalize`）。
5. **坐标与像素对齐红线**：`view_engine.rs` 中的 `snap_origin` / `map_pt_snapped` / `draw_impl` 和 `state.rs` 中的 `actual_size_at` 直接影响 1:1 像素精确度与双击锚点精度。整数缩放（尤其 1:1）与矢量图必须保持物理像素对齐；平移手势只依赖 egui 的 `primary_down` 和 `pan_last_pos`。
6. **跨线程重绘唤醒**：后台线程唤醒界面重绘使用 `window_shell::wake_repaint()` 配合引擎内 `ctx.request_repaint*`。

## 文件关联与安装/卸载约定

- 文件关联只写 `HKCU`，不强行修改系统 `UserChoice`。
- 项目有两种安装模式，卸载入口严格分开：
  - **Inno 安装版**（安装程序）：只通过 Windows「安装的应用」或开始菜单的 Inno 卸载器卸载；安装包内不包含也不调用便携模式的 `--install` / `--uninstall`。
  - **便携模式**（zip 包）：使用包内的 `install-KakaView.bat` / `uninstall-KakaView.bat`（对应 `src/install.rs`）。
- 如果新增或移除了文件关联格式或右键菜单，必须同步修改三处：`src/assoc.rs`、`installer/kakaview.iss` 中的卸载清理清单（`ProgIdsList()` / `AllExtsList()`），以及相关文档。
- `THIRD_PARTY_NOTICES.md`、`LICENSE`、`使用说明.txt`、`licenses/` 与 `assets/` 下的许可证文件都会随安装包分发，修改打包脚本时不要漏掉。

## 提交 Pull Request 前检查

请确保本地通过以下检查：

```powershell
cargo check --all-targets   # 必须 0 警告
cargo test --all-targets
```

如果你改动了画布坐标映射、缩放、旋转或 `view_engine.rs` / `state.rs` 中的像素对齐逻辑，请额外运行 1:1 像素回归测试（需安装 Python 3、`Pillow`、`numpy`）：

```powershell
cargo build --release --bin kakaview
python -X utf8 qa-shots/verify_1to1_e2e.py
python -X utf8 qa-shots/verify_1to1_stress.py
```

测试期间会打开真实窗口并模拟鼠标键盘操作，请不要切换窗口焦点或同时运行其他图形界面自动化测试。

## 发布新版本（维护者）

1. 修改 `Cargo.toml` 中的 `version` 并更新 `Cargo.lock`。
2. 运行 `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-installer.ps1` 生成 `dist/KakaView-Setup-<版本>.exe`、`dist/KakaView-<版本>.zip` 和 `dist/latest.json`。
3. 在 GitHub 仓库创建标签为 `v<版本>` 的 Release，上传上述安装包、便携 zip 以及 `dist/latest.json`。软件内置的更新源会自动指向 `releases/latest/download/latest.json`，已安装用户即可检测到新版本。
