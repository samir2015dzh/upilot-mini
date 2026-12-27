# UPilot-mini 的程序

`:latest` 镜像里跑的就是它。安装、配置和升级见[仓库首页](../README.md)，这里只讲开发。

## 编译

```bash
cd rust && cargo build --release
export UPILOT_CONFIG=/path/config.yaml
./target/release/upilot-mini --dry-run    # 离线自检：不联网，用状态库的副本，不删文件
./target/release/upilot-mini login        # 扫码登录，把 cookie 写进配置文件
./target/release/upilot-mini              # 正式运行，Ctrl+C 停止
```

- 可以直接用 Python 版的配置和状态库，但**两版不要同时跑同一个状态库**。
- `login` 会把所选身份（`p115.app`）在别处的登录挤下线，原来的配置文件留在 `config.yaml.bak`。
- `upload.mode: rapid_then_upload` 会真的上传文件内容、占用上行带宽，默认的 `rapid_only` 永远不会。
  没传完的文件会留下断点，两版可以互相接着传。
- 开着 `upload.delete_after_upload` 时，秒传命中或普通上传得到 115 确认后，会删除本地源文件。第一次试建议先关掉。
- **洗版会真删**：开着 `upload.cleanup_previous_versions`（默认开）时，同一集的旧版会被移进 115 回收站。
  打开 `upload.cleanup_dry_run` 就只记录、不删除。
- 面板就是 Python 版那一套（`app/static/`，编译进程序里），登录状态也通用：换版本后不用重新登录。
  `--dry-run` 不上传、不发通知，但同样会打开面板，在上面**保存设置会写进真的配置文件**，点任务操作只影响状态库的副本。
- 在面板保存设置会重写配置文件，手写的注释会丢，与 Python 版相同；上一份留在 `config.yaml.bak`。
- 面板默认监听所有网卡、不用登录。端口被占用时程序会说明原因并退出。

## 开发

```bash
cd rust
cargo test
cargo build --bins --examples
tests/image.sh <镜像>            # 镜像冒烟测试，需要 Docker
python tests/parity.py          # 配置、扫描、集数识别：与 Python 版逐项比对，只需要 PyYAML
python tests/parity_cleanup.py  # 洗版：两版必须留同一份、删同样的文件
python tests/parity_upload.py   # 秒传：协议数据和完整流程
python tests/parity_transfer.py # 普通上传、通知、扫码登录：比较请求、云端拼出来的内容和状态库
python tests/parity_panel.py    # 面板：同一串请求发给两版，比较应答、状态库和写回的配置
```

- `app/` 下的 Python 代码是标准答案。这些比对脚本用同样的输入跑两版，结果必须一致；
  故意不同的地方列在各自的 `KNOWN_DIFFERENCES`。
- 后四个需要 `requirements.txt` 里的全部依赖。都不联网，每个不到一分钟。
- 完整流程对着本机的假 115 和假阿里云跑。能改请求地址的入口只在 `examples/parity.rs` 里，
  正式程序只会把 cookie 发给 115；普通上传的数据直接传给阿里云，用 115 发的临时令牌，不带 cookie。
- 改了 Python 版的默认值或设置页字段后，运行 `python tests/parity.py --export` 更新 `data/*.json`。

## 跟进 p115 的更新

p115 是 Python 库，Rust 版要自己维护协议代码。`.github/workflows/p115-upstream.yml` 每周做两件事：
对比我们用到的函数，以及用最新版 p115 生成加密、签名和错误码数据让 Rust 版核对。
有变化或不一致就开 issue，**由人确认后再改**，不会自动改代码或发布。

## 发布镜像

只能手动发布，合并代码不会自动推：GitHub 仓库页 → Actions →「Rust 版测试」→ Run workflow，分支选 `main`，勾选 publish。
全部测试和两种架构的镜像试跑都通过后，才会推送 `:latest` 和 `:sha-<提交前 7 位>`。

## 许可证

GPLv3，全文见仓库根目录的 [`LICENSE`](../LICENSE)。

`src/cipher.rs` 移植自 p115cipher 0.0.6。它的许可证全文和源码里写的是 GPLv3，PyPI 上的信息却写着 MIT，
这里按更严格的 GPLv3 处理。镜像里的 `/usr/share/doc/upilot-mini/` 附有许可证，以及用到的开源库各自的许可证。
