# UPilot-mini Rust 版（移植中）

目标是换掉 Python 版，但**配置文件、状态库、接口和面板都不变**，随时能换回去。
现在还不能上传，日常使用请继续用 Python 版镜像。

| 阶段 | 内容 | 状态 |
|---|---|---|
| 1 | 配置、状态库、目录扫描、集数识别，`scan-once` | 完成 |
| 2 | 115 客户端、秒传、重试、限流和登录失效处理，`--dry-run` | 未开始 |
| 3 | 洗版清理和同集巡检（先只演练，与 Python 版对比） | 未开始 |
| 4 | 网页面板 | 未开始 |
| 5 | 扫码登录、通知、分块上传 | 未开始 |
| 6 | 单独的镜像标签试跑，稳定后替换 | 未开始 |

## 开发

```bash
cd rust
cargo test
cargo build --bins --examples && python tests/parity.py   # 与 Python 版逐项比对，只需要 PyYAML
UPILOT_CONFIG=/path/config.yaml cargo run -- scan-once
```

- `app/` 下的 Python 代码是标准答案。`tests/parity.py` 用同样的输入跑两版，结果必须一致；
  故意不同的地方列在该文件的 `KNOWN_DIFFERENCES`。
- 改了 Python 版的默认值或设置页字段后，运行 `python tests/parity.py --export` 更新 `data/*.json`。

## 跟进 p115 的更新

p115 是 Python 库，Rust 版要自己维护协议代码。`.github/workflows/p115-upstream.yml` 每周对比一次
我们用到的函数，有变化就开 issue 附上差异，**由人确认后再改**，不会自动改代码或发布。
第 2 阶段写好加密和签名后，还会用最新版 p115 生成测试数据给 Rust 版核对。
