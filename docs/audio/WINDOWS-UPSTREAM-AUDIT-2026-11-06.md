# Windows 远端基线核对（2026-11-06）

本轮已刷新 GitHub 远端并对照当前工作树。结论：当前 Windows 源码已包含远端最新 Windows 整合分支的全部提交，没有需要补入的上游提交。未执行 merge、cherry-pick、reset 或产品源码覆盖。

## 对照基线

仓库：<https://github.com/monet4070/TailSync>。

| 项目 | 核对结果 |
|---|---|
| GitHub Windows 整合分支 | `codex/wpf-network-align-2026-10-31` |
| GitHub 剪贴板整合分支 | `codex/clipboard-onboarding-fixes-2026-10-31` |
| 两分支当前提交 | `04f156c9bc05d25b7aa596604c24f18e0aff0c78` |
| 本地分支 | `codex/audio-mvp` |
| 本地 HEAD | `c0553bc8f5831c2ff39287b69d60b820a2b1a76c` |
| 上游独有提交 / 本地独有提交 | `0 / 7` |

使用 `git fetch origin`、`git ls-remote --heads origin` 和 GitHub REST 分支信息交叉核对。远端基线是本地 HEAD 的祖先；7 个后续提交属于声音接力及相关修复、验收记录。当前未提交的音频改动另行保留。

## 文件与功能核对

逐一比较远端跟踪的 520 个 `windows/` 文件与当前磁盘内容：507 个完全一致，13 个发生音频集成、依赖或打包相关改动，0 个缺失。另新增 `AudioRelayPanel.cs` 和 `src/audio.rs` 两个音频文件。完整文件清单保存在本轮证据目录的 `files.json`。

以下远端提交均已包含：

| 提交 | 已保留的改动 |
|---|---|
| `c5b9f6b` | helper protocol 3、第三方图片与 QQ 修复、WPF 窗口生命周期 |
| `916855c` | WPF 配对验收与本地交付记录 |
| `7ca0f8d` | 配对完成回执与 Windows 连接稳定性 |
| `36533cc` | 打包 GUI 等待后台启动、helper 探测校验 |
| `a699ade` | WPF 剪贴板引导修复与 Windows 适配器整合 |

重点核对的剪贴板实现、WPF 主窗口生命周期、clipboard helper Windows 实现与格式模型、共享 HTML 合成和 native policy 文件均与远端完全一致。音频修改涉及的 WPF 连接页、后台桥接、网络入口和打包脚本也已对照；helper protocol 3 的打包检查仍然保留。

## 验证与范围

- 跨平台契约检查通过：共享 Rust、68 个 Swift API 命令、JSON 模型、深链和 IPC 等约束。
- `scripts/check-windows-host.sh` 通过：Rust 格式检查、`cargo check --locked --all-targets`、`cargo test --locked --lib --no-run`。
- `git diff --check` 通过。
- Windows host 检查在 Mac 上编译，不覆盖 Windows 条件编译分支、WPF 原生编译、Windows 打包或实机运行。编译出现两项非 Windows host 下的未使用代码警告，检查退出码为 0。
- 本轮未检查用户 Windows 上实际运行的 exe，源码完整不代表设备已安装最新包；未生成新的 Windows 安装包。

证据目录：`artifacts/audio-mvp/win-upstream-audit-20261106/`。操作前备份：`artifacts/audio-mvp/win-upstream-backup-20261106-224720/`，包含原有已跟踪差异及未跟踪文件。本轮只添加核对报告及证据，保留原有音频工作。
