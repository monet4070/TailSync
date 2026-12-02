# B 批共同采样测量规程

本工具测量的是**两端模拟输出被同一 ADC 采集时的时间差**，扣除输入通道的固定偏差。它不把 RTT、应用队列、设备声明延迟相加称为声学延迟，也不证明从原始输入到扬声器的绝对延迟。当前没有共同采样硬件；仓库样例全部是合成验证，不能用于 G2／G4 实机结论。

## 硬件与参考点

使用一台具有至少两个同步 line input 的音频接口，在同一录音应用中录成一个双声道／多声道 WAV。输入 1 接发送端的一路输出，输入 2 接接收端对应的一路输出。已知信号为单声道，播放时可复制到左右；要比较完整立体声则用同一时钟的四输入接口。两只 USB 设备分别录音再合并文件不符合此规程。

记录接口型号、输入／输出设备与驱动、采样率、线缆、输入增益、系统／接收音量、测量参考点和软件版本。保持两路输入处理关闭：自动增益、噪声抑制、声场处理、限幅等会改变幅相。关闭接口回送／录音监听，避免已采集信号进入系统采集形成反馈。使用合适的 line input 与保守输出电平，不直接把扬声器功放输出接入接口。

接口／线缆／输入增益／通道映射／采样率／参考点变化后重新校准。设备报告的 HAL／WASAPI 周期、buffer、latency 与 safety offset 单列，不代替共同采样。当前 Mac 的只读 HAL 属性和双端静音 probe 结果保存在 B 批 evidence，未知字段为 null。

## 工具与已知信号

工具只读写文件，不启动声音或录音。需要 Python 3.10+ 与 NumPy；本机可用的 Python 为：

```sh
AUDIO_PYTHON=/Users/local-user/.cache/codex-runtimes/codex-primary-runtime/dependencies/python/bin/python3
$AUDIO_PYTHON scripts/audio-measurement.py generate \
  --directory artifacts/audio-mvp/measure-cal-signal --duration 30 --count 40
$AUDIO_PYTHON scripts/audio-measurement.py generate \
  --directory artifacts/audio-mvp/measure-run-signal --duration 602 --count 1000
```

其他主机可使用安装了 NumPy（>=1.24）的 Python。源 WAV 为 PCM16，支持 44.1／48／96 kHz；含连续低电平宽带背景和每次内容不同的 40 ms 标记。连续背景用来检查标记间的中断；每个标记有独立内容与 ID，避免持续纯音的周期歧义。signal.json 保存生成算法、seed、时刻和实际 WAV 的 SHA256；分析时会验证资产指纹。

初次方法检查至少取得 100 个有效延迟事件；主要配置正式比较建议至少 1000 个有效事件。事件不足不会补成零或声称尾部分位数稳定。工具报告样本数和有效比例，主结论仍按独立运行比较，不把每个音频样本当独立实验。

默认全局锚点只搜索录音最初 30 秒内前八个已知标记；应先开始录音，随后在 30 秒内开始播放。标记间允许 source 相对 ADC 的 ±1000 ppm 漂移搜索；这不表示两个录音输入可以使用独立时钟。实际两端输出差直接来自同一文件的通道位置，不用墙钟或跨机器时间戳补齐。

## 校准

先将同一路已知输出通过合适的分线／路由同时送入两个采集输入，录制 30 秒校准信号。使用同一设备、通道、采样率和输入增益；校准记录不能经过 TailSync 两条不同的输出路径。参考 [metadata 示例](measurement-metadata.example.json)，复制为本地 cal-metadata.json，填写实际信息；确认同一硬件时钟和关闭输入 DSP 后再把两个 confirmed 字段改成 true。示例默认不能通过验收。

```sh
$AUDIO_PYTHON scripts/audio-measurement.py calibrate \
  --recording /absolute/path/calibration.wav \
  --signal artifacts/audio-mvp/measure-cal-signal/signal.json \
  --metadata /absolute/path/cal-metadata.json \
  --min-delay-ms -20 --max-delay-ms 20 \
  --output /absolute/path/run-001/calibration.json
```

记录软件应导出一个含两路输入的未压缩 WAV，PCM16／24／32 或 IEEE float32／64；支持 WAVE_FORMAT_EXTENSIBLE。截断、非有限值、压缩文件、RF64、多 data chunk 或大于 512 MiB 的单文件会明确拒绝，长测试拆成独立运行。保留原始 WAV 与元数据，不只留截图。

校准要求至少 20 对有效标记、有效比例 >=90%、无明显削波，偏差 p95 残差 <=2 ms、偏差线性漂移绝对值 <=10 ppm。固定通道偏差取中位数；误差预算为观察到的 p95 偏差残差加一采样点，**不是统计置信区间，也不覆盖未知的 DAC／ADC 或波形匹配系统误差**。不稳定偏差应先检查硬件时钟、路由与 DSP。

## 两端输出差与中断

用正常 GUI 建立一个明确的模式／方向会话，在发送端播放已知信号。同时记录发送端输出与接收端输出；保留播放前后的余量，结束后至少再录 1 秒。路径、音量、模式、完整组件指纹和实验扰动必须写入每轮记录。

```sh
$AUDIO_PYTHON scripts/audio-measurement.py analyze \
  --recording /absolute/path/two-outputs.wav \
  --signal artifacts/audio-mvp/measure-run-signal/signal.json \
  --metadata /absolute/path/run-metadata.json \
  --calibration /absolute/path/run-001/calibration.json \
  --min-delay-ms -50 --max-delay-ms 500 \
  --output /absolute/path/run-001/result.json
```

run-metadata 沿用校准的 capture_chain_id、capture_device、origin、reference_point、采样率、输入通道，wiring 改为实际双端接线，routing 描述实际运行。校准与正式运行可以使用同算法家族的不同长度信号；每份源资产仍独立校验 SHA256。规则版本、采集链或通道改变时不能复用旧校准。

匹配使用归一化 FFT 互相关；允许极性反转，记录相关性、峰值歧义比与亚采样峰估计。默认相关性下限 0.65，竞争峰比下限 1.35，2 ms 外的竞争峰用于拒绝重复／周期性歧义。默认搜索范围明确给出，范围外的事件记为未匹配，不能拿窗口边缘当真实峰。更改规则必须产生新的规则版本并在比较前冻结，不按观察到的收益倒推阈值。

输出包括校准前／后的 p50、p95、p99、最大／最小、有效事件数与比例、1000 事件目标是否达到、每个标记的有效性，以及独立的中断摘要。>=100 个有效事件、>=90% 覆盖、校准与元数据一致时才可能给出 HARDWARE_MEASURED；缺证据写 INSUFFICIENT 并返回退出码 2。所有结果路径应独立；工具拒绝覆盖已有结果。合成输入使用 origin=synthetic，结果只能是 SYNTHETIC_ONLY，不能转成实机结论。

中断分析以 20 ms 窗、10 ms 步长比较两路已记录信号，使用匹配标记插值的时差对齐。先按成功标记估计两路增益比例，目标 RMS 低于预期 20 dB 判为静音窗口；局部最高相关性 <0.30 判为低相似度窗口。报告最长区间、区间数、覆盖窗数和 20 ms 边缘不确定性。这些是冻结的信号判据，**不等同可听中断或 PLC 次数**。标记缺失、静音和波形失配分开报告；严重波形变化、声道串音、未知 DSP 或插值跨越长缺口时应回看原始记录并追加方法验证。

## 结果模板与可复核性

每轮目录保存：原始共同采样 WAV、metadata、signal.json／源 WAV 指纹、calibration.json、result.json、双端元数据日志及覆盖摘要、baseline.json、操作与失败原因。结果会保留逐事件拒绝理由；失败运行不删除。私人输出 WAV 只放在本地 artifacts／导出目录，不提交公开仓库。

`scripts/validate-audio-measurement.py --directory <新目录>` 可以复现完整 CLI 合成链：恢复已知通道偏差、可变路径延迟、静音缺口，并拒绝独立时钟声明。它没有录制硬件，也没有经过实际 Opus／设备路径，不能将该误差当作真实测量系统保证。真实 Opus 波形失配、模拟通道、路由以及听感判据仍需硬件到位后验证。
