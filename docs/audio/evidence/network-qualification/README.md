# 网络准入验收证据

JSON 结果保留指标和判定；重复状态较多的完整事件序列使用无损 gzip 压缩（`*-events.json.gz`）。文本日志统一换行与行末空白，JSON 重新缩进，未修改数值或结论。

`environment-old-worker-rejected.txt` 是预期失败的回归负例，旧 worker 不应通过；`environment-fixed-worker-accepted.txt` 是修复后的同一测试。`fixed-network-v2-iroh-audio-result.json` 保留网络通过后原生权限初始化超时，不能计为声音短测通过。

`source-sha256.json` 绑定源码及构建输入，`package-sha256.json` 绑定候选 ZIP。诊断使用临时公开身份，不含私钥、历史库或采集 PCM。
