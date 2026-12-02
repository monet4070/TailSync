# Windows 新提交整合（2026-11-06）

上一轮核对之后，远端 `codex/wpf-network-align-2026-10-31` 从 `04f156c9` 更新到 `db8fed11ec4b4dd75c2e72f3a32685cd82b357f4`。本轮将两个新增提交合入 `codex/audio-mvp`，保留原有声音接力工作。

## 整合内容

- `53279e613123dd788a3f3769bb98d8e190681d09`：Windows 预览下拉箭头、Markdown 字号及文字渲染；历史删除后的选中项与滚动位置；右键交互；复合内容诊断与按格式恢复。
- `db8fed11ec4b4dd75c2e72f3a32685cd82b357f4`：日常同步问题的回归复现，包含 4 项 runtime 测试和 1 项共享网络接收测试。

采用合并保留上游提交历史。预合并和实际合并均无冲突；新提交涉及的文件与原有未提交改动没有重叠。操作前备份的 70 个工作文件在整合后保持逐字节一致，未将其混入本轮合并提交。额外调整仅为新增 runtime 测试的 rustfmt 排版及本记录。

## 验证

| 检查 | 结果 |
|---|---|
| .NET 10 WPF Release 交叉编译 | 通过，0 警告、0 错误 |
| Native presentation checks | 33 项通过，含新增删除选中项与按格式恢复检查 |
| runtime 原有单元测试（`--lib`） | 93 项通过、1 项跳过 |
| Windows Rust host 检查 | fmt、`check --all-targets`、`test --lib --no-run` 通过 |
| 跨平台契约检查 | 通过 |
| 新增 runtime 回归复现 | 4 项失败，与上游提交说明一致 |
| 新增网络接收回归复现 | 1 项失败，首次 ACK 为 `Superseded`，再次为 `Applied` |

所有运行测试通过 `scripts/run-isolated-tests.mjs` 使用隔离数据。网络复现使用测试身份和 RecordingPlatform，不访问用户剪贴板。

Windows WPF 为 Mac 上的交叉编译，未执行 Windows 界面或 named-pipe 实机验收。Windows 原生 smoke、后台生命周期和网络验收脚本需要 Windows exe 与 Windows 系统；本轮不记为通过，也未生成或替换完整 Windows 安装包。

## 新增测试揭示的未修复问题

这次上游测试提交保留了问题复现，并未包含对应修复；没有跳过、删除测试或放宽断言。

1. WPF 对普通旧历史或文件记录携带 `restoreOriginalId`，恢复接口返回 `invalid_argument`。
2. 来源追踪累计 128 个已完成但被用户后续复制覆盖的回执后，拒绝第 129 次发布。
3. 复合接收端临时资源压力被发送方当作永久拒绝，未进入可重试路径。
4. 本会话 helper 退出但读取回执失败后，未完成 intent 无法自动恢复。
5. 接收循环空闲等待时用户先本地复制，之后到来的新远端复制仍使用旧接收代次，第一次被判为 `Superseded`。上游提交说明此平台复现上传时尚未运行，本轮已实际复现。

因此本轮结果是「新提交已整合并完成可用平台验证」，不代表上述 5 个同步问题已修复，也不代表全量回归已通过。

## 证据

目录：`artifacts/audio-mvp/win-upstream-integration-20261106-230036/`。

- `backup/`：操作前状态、staged/unstaged patch、70 个工作文件及 SHA-256。
- `result.json`：上游与合并提交、原工作文件完整性、检查结果。
- `logs/`：WPF 编译、33 项 presentation checks、runtime 单元测试、两组新增复现、Windows host 编译与跨平台契约输出。

此前 [Windows 远端核对报告](WINDOWS-UPSTREAM-AUDIT-2026-11-06.md) 对应远端仍为 `04f156c9` 的历史时点；本记录对应随后更新到 `db8fed11` 的整合。
