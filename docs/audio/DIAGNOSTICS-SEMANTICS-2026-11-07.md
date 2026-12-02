# A 批诊断字段与操作约定

适用：诊断 schema 2；worker IPC 仍为 2，TSA1 媒体头、10 ms 帧、30 ms 网络等待、八帧 jitter 上限和原生起播规则没有因诊断改变。字段由 Mac／Windows 同一个 worker 记录；平台不支持的测量为 `null`，不能当成零。所有内容是元数据，不记录 PCM、音乐内容、私钥、用户身份或网络地址。

## 时间、单位与窗口

| 字段 | 定义／单位 | 有效性与限制 |
| --- | --- | --- |
| `start.schema/origin/role` | schema 2；`live` 或 `offline_fault_fixture`；send／receive | 离线夹具不证明声卡或网络表现 |
| `us` | 自该 worker 原生指标时钟建立起的单调微秒 | 不同设备不可直接相减得单向延迟；`unix_ms` 只作会话定位 |
| `gap_us` | 本次媒体 tick 与前次 tick 的间隔，微秒 | 摘要模式不会保存每一次 tick |
| `max_tick_gap_us` | 自上次采样以来的最大媒体 tick 间隔，微秒 | 摘要仍可观察调度尖峰；不是所有 tick 的分布 |
| `thread_cpu_us/thread_id` | 当前媒体线程累计用户态＋内核态 CPU 微秒／OS 线程 ID | Mac 为 CLOCK_THREAD_CPUTIME_ID；Windows 为 GetThreadTimes 的两项 100 ns FILETIME 之和除以 10。失败为 null，跨线程或倒退区间无效；不是进程树 CPU |
| `pcm_samples/pcm_rate/channels` | 应用环内交错样本个数／此环每声道 Hz／声道数 | PCM 毫秒＝samples×1000/(rate×channels)。播放环固定 48 kHz 双声道；采集环用当代设备采样率，不能将物理输出率套到播放环 |
| `queue/stats.queue_frames` | jitter 网络队列内 10 ms 媒体帧数 | 不等于传输字节队列，也不等于原生 PCM 占用 |

分析器保留完整文件的 start／end／丢记录检查，再选择窗口；计数报告窗口内第一至最后 tick 的差，并明确有效起止。采样边缘、counter 回退、必需计数缺失、无法解释的采样间隙、损坏 gzip／JSON、重复或缺少结束记录、字节／时间上限和丢记录都不会被悄悄当作完整证据。`--require-complete` 会对此返回退出码 2。摘要不提供逐包间隔，旧 schema 没有新字段时保持未知。

## 异常与重置

| 字段 | 语义 | 禁止的推断 |
| --- | --- | --- |
| `stats.lost` | 播放 deadline 已到，但被选择序号没有包：期限缺帧 | 不能证明物理网络丢包；可能稍后到达 |
| `stats.late_arrivals` | 播放已开始后，到达包的序号早于当前应播序号；排除首次启动窗口前的丢弃 | 不包含调度主动跳帧；可能包含已经播过序号的重复包 |
| `stats.scheduler_skipped` | 调度恢复主动推进的 10 ms 时间线帧数 | 不是网络实际丢包 |
| `stats.late` | 保留给旧端的历史合计＝晚到＋调度跳帧 | 分析器不会将它重命名为纯网络迟到 |
| `stats.plc_frames` | 为本次应输出帧调用空包解码；包括期限缺帧和有包但解码失败的回退，每输出帧最多一次 | PLC 不等于可听静音；不包含仅推进解码器历史的补偿 |
| `stats.scheduler_plc_frames` | 小幅跳帧后，仅推进解码器历史而不输出的空包解码次数 | 不等于交给声卡的 PLC 帧 |
| `stats.decoder_resets` | discontinuity 导致的解码／重采样历史重置次数 | 设备重建另见 device_reset；不是所有设备事件的合计 |
| `stats.startup_discarded_packets` | 首次播放前主动舍弃的旧包 | 不算播放期间晚到 |
| `stats.resyncs` | jitter 时间线重定位累计次数，包含设备变更重置 | 需结合 device_reset、device_recovery 与 play.discontinuity 判断原因 |
| `native_underruns` | 播放已预存后，实际回调请求样本多于可读 PCM 的回调次数 | 启动预存静音不计；发送侧 null，不可用零宣称正常 |
| `native_overflow` | 采集回调无法写入完整交错样本的累计回调次数 | 不再每秒清零；`stats.overflow` 仍保留 jitter／原生旧合计 |
| `last_underrun_*` | 最近欠载时刻／缺少的交错样本数 | 从未欠载时 null；末次值不能重建每次缺口 |
| `device_reset` | worker 观察到原生设备代次变化并清空旧时间线 | 不代表所有设备驱动内部重建均可见 |

`native_underruns`、callbacks 等原生原子量由回调更新，worker 快照不是跨全部字段的原子事务；停止前最后快照与停止后的最后一个回调之间仍可能有短尾部。结束记录确认原生停止顺序，不声称此尾部每个 callback 都被快照覆盖。需要声卡末尾精确计数时应另外采集停止后原生快照。

## 传输与原生有效性

| 字段 | 定义／有效平台 | 限制 |
| --- | --- | --- |
| `transport.udp_tx/udp_rx` | QUIC 实现 UDP datagram 计数 | 包含控制／质量预检，不等于音乐包数量 |
| `transport.datagram_tx/datagram_rx` | QUIC DATAGRAM frame 计数 | 仍非物理网卡时间戳 |
| `transport.lost_packets` | QUIC 路径丢失的 QUIC 包 | 不能逐包映射成音频丢失 |
| `transport.send_buffer_space_bytes`、`tx.send_space_before/after` | 采样时／提交前后的空闲 DATAGRAM 发送缓冲字节 | 发送预算 2400 字节含实现记账；采样之间可能变化，不反推精确排队时长或被淘汰旧包数；send 成功不证明旧包全送达 |
| `device_buffer_frames/device_padding_frames` | Windows WASAPI 实际 buffer／当前 padding 的设备帧 | Mac 或尚未初始化为 null；padding 仅接收侧有效 |
| `device_empty/last_device_empty_us` | Windows 已写过输出后观察到 padding 为零的次数／最近时刻 | 不是应用环欠载计数；发送侧和 Mac 为 null |
| `capture_discontinuities/synthetic_silence_samples` | Windows loopback 断续标记数／补入的交错静音样本数 | Mac 和接收侧 null；不以零填补未采集字段 |
| `last_callback_us/max_callback_gap_us/max_callback_samples` | 原生回调时刻／累计最大间隔／最大交错请求样本 | 无回调为 null；间隔至少需两次回调 |
| `min_playback_samples` | 首次预存后观察到的最小应用环占用 | 未观察时 null，不导出 u64::MAX 哨兵 |

## 受控配置与清理

新 worker 提供三个独立 CLI 入口，不通过媒体 IPC 注入诊断，不修改签名包：

```sh
/path/to/tailsync-audio-worker --diagnostics-configure summary
/path/to/tailsync-audio-worker --diagnostics-configure detail
/path/to/tailsync-audio-worker --diagnostics-configure off
/path/to/tailsync-audio-worker --diagnostics-status
```

Windows 使用 PowerShell `& 'C:\路径\tailsync-audio-worker.exe' --diagnostics-configure summary`。配置位置为 Mac `~/Library/Application Support/TailSync/audio-diagnostics.json`、Windows `%LOCALAPPDATA%\TailSync\audio-diagnostics.json`。CLI 生成 version 1 配置：15 分钟授权有效期，每会话最多 900 秒、64 MiB；summary 每秒一次 tick，detail 最多每 5 ms 一次 tick＋逐包事件。默认无配置时关闭，开启后默认使用 summary；旧的包内 marker 已移除。关闭或过期后新的会话不记录；在运行中的会话沿用启动时配置并受本次时长上限约束。

配置严格拒绝未知字段／版本；duration_seconds 范围 1–900，max_bytes 范围 4096–67108864。无效配置或无法创建日志时仅禁用诊断，并写 stderr，音频继续。Unix 配置与日志新建权限为 0600；Windows 使用当前用户临时目录及其 ACL。入口不会打开声卡或网络。

日志写入系统临时目录 `tailsync-audio-diag-<pid>-<unix_ms>.jsonl`。512 个固定大小事件槽、有界 try_send；热路径不构造 JSON／字符串／Box，不访问磁盘。写线程复用序列化缓冲；达到字节上限仍为终止记录保留空间。实际 Event 大小及队列预算见 overhead-release.json（Mac arm64 为 552 字节／槽，槽内容约 276 KiB，加通道与写缓冲开销）。

停止顺序：媒体 loop 结束并提供最后快照 → 原生 Native 析构并停止回调 → 关闭记录入口并等待最多 150 ms 排空 → 媒体连接清理及 Stopped。150 ms 是等待超时，OS 调度可能使观测稍长；父进程原有的 Stop 发送上限 200 ms、等待 1 秒后 kill 是最终 worker 收敛边界。写线程无 join；磁盘永久阻塞不阻止进程退出。非正常初始化／原生驱动卡住仍由父 watchdog 收敛，不能承诺驱动本身在 150 ms 内返回。

`diagnostics_end` 保存 reason、native_stopped、attempted／written／dropped 和 limited。若磁盘失败或排空超时，stderr 保存 drained／dropped／io_error／limited，文件可能没有结束记录；分析器据此标记证据不足，不能伪造完整尾部。written 是已交给文件缓冲的记录数，只有最终 flush 成功才存在可读的正常结束记录。

文件不自动上传或提交。导出时一并保存 stderr 和组件清单；私人实机记录留在 artifacts 本地目录。完成分析后按完整文件名删除相应诊断文件，过期配置可保留或用 off 关闭；不主动清理其他会话的日志。此批公开证据只有合成元数据和工具输出。完整产品诊断／导出 UI 仍属后续可选项。
