# Mac 静音发送修复（2026-11-06）

## 问题与原因

用户通过正常 GUI 验证 Windows → Mac 可用，而 Mac → Windows 在启动或暂停播放时断开。Mac 的实际状态为 `no PCM from system audio: permission revoked, denied or device stopped`。双方同时看到的 `time out`／encrypted-record EOF 是不同阶段的连接结束提示，不能直接认定为校园网隔离。

同一环境下，Mac 正在播放测试音时，用户确认 Windows 能听到且连接稳定。CoreAudio 的 tap-only aggregate 在默认输出完全空闲时没有运行的输出时钟，因而没有采集回调；worker 的 2 秒无样本保护将正常静音误判为设备或授权故障。

另发现两项配置问题：Hardened Runtime 的主 App／worker 缺少 audio-input entitlement；Windows 候选已移动到桌面、换网后原防火墙程序路径和对端 IP 过期。两者已修正，但单独修正不足以解决静音断开。

## 修复

- Mac 捕获期间，用绑定会话原始输出设备的 `AVAudioEngine`／全零 `AVAudioSourceNode` 保持输出时钟运行。Tap 因此在没有应用播放时也持续返回真实静音 PCM。
- 不开启麦克风设备，不改变默认音频设备或系统音量，不通过放宽无 PCM 超时、堆积 PCM 或补播旧声音来保持会话。
- 主 App 和 worker 带 `com.apple.security.device.audio-input`；社区 worker 同时保留已有的本地 dylib 加载 entitlement。构建脚本检查两个签名中的 audio-input，并执行库加载自检及 deep/strict 签名验证。
- 默认输出变化仍停止会话；切换耳机／扬声器后须重新发起。
- 当前 Windows 规则匹配 `C:\Users\local-user\Desktop\windows-wpf` 中的 backend／worker，远端仅允许当前 Mac `10.17.63.104`；没有关闭防火墙或改成任意来源。

## 验证

| 检查 | 结果 |
|---|---|
| 旧版、无应用播放时的真实原生采集 | 0 次回调、0 样本，probe 失败；见 `silent-capture-before.json` |
| 修正版、同样静音条件下的真实原生采集 | 249 次回调，253952 个样本，energy=0；见 `silent-capture-probe.json` |
| 正式修正版 GUI 从静音启动 Mac → Windows | 用户在 Windows 显式允许接收后确认连接正常；Mac 显示 active |
| 正式 GUI 静音→短测试音→静音→再次短测试音→静音 | 自动测试窗口 39.82 秒；前后 GUI 均 active，接力 worker 仍为同一进程；见 `gui-silence-resume-events.json`。用户确认 Windows 听到两段测试音；见 `gui-silence-resume-result.json`。统计是状态和进程检查，不是声学延迟测量 |
| 构建与签名 | Swift 原生编译、完整 `.app` 构建、deep/strict 签名验证、库加载自检、两个 audio-input entitlement 检查均通过 |

首次候选的核心／Swift／Windows 构建测试和基线已知集成失败仍见 [验收记录](ACCEPTANCE-2026-11-06.md)。本次不重复宣称未执行的八小时长稳、全系统权限撤销矩阵或延迟门槛通过。临时系统诊断原始日志未随包分发；证据只保留必要的计数和测试事件，不含采集音频。
