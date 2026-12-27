"""配置加载：/config/config.yaml 为主，环境变量可覆盖 cookie。"""
from __future__ import annotations

import math
import os
import re
import shutil
import tempfile
import threading
from pathlib import Path

import json

import yaml

CONFIG_PATH = Path(os.environ.get("UPILOT_CONFIG", "/config/config.yaml"))
EXAMPLE_PATH = Path("/app/config/config.example.yaml")
# 面板**实际监听**的端口（webui.serve() 绑定成功后写入）。
# 用途：http.port 是「改了要重建容器」的项，但保存会立刻落盘 —— 而绑定不会变。
# 健康检查若只按配置里的端口去查，用户一改端口、还没重建容器，容器就立刻变成
# unhealthy（服务其实好好地在旧端口跑），监控显示异常，配了 depends_on:
# service_healthy 的地方还会被卡住。所以用这个文件兜底。
PORT_FILE = CONFIG_PATH.parent / ".http_port"

# 配置落盘的互斥锁。
# webui 是 ThreadingHTTPServer（每个请求一个线程），主循环的 115 cookie 同步也在
# 自己的线程里调 save() —— 两边可以同时进来。原来既没有锁、.tmp 又是固定路径：
# 一个线程刚写完 tmp 就被另一个的 os.replace 消费掉，前者立刻报 FileNotFoundError；
# 还有 PermissionError（文件正被占用）。实测 4 线程并发 save：613/1000 次抛异常，
# 落盘内容还会撕裂。
_SAVE_LOCK = threading.RLock()

# 115 客户端身份（app 值取自 p115client.const.APP_TO_SSOENT）；中文标签对齐 115 官方客户端。
# 用途：所有 115 请求（目录 / 秒传 / 上传）都用它当身份，挑一个自己平时不用的端。
APP_OPTIONS: list[dict] = [
    {"value": "115ipad", "label": "115(iPad端·旧版)"},
    {"value": "ipad", "label": "115(iPad端)"},
    {"value": "115android", "label": "115(Android端·旧版)"},
    {"value": "115ios", "label": "115(iOS端·旧版)"},
    {"value": "tv", "label": "115网盘(Android电视端)"},
    {"value": "apple_tv", "label": "115网盘(Apple电视端)"},
    {"value": "wechatmini", "label": "115生活(微信小程序)"},
    {"value": "alipaymini", "label": "115生活(支付宝小程序)"},
    {"value": "harmony", "label": "115(鸿蒙端)"},
    {"value": "web", "label": "网页版"},
    {"value": "windows", "label": "Windows 电脑端"},
    {"value": "mac", "label": "macOS 电脑端"},
    {"value": "linux", "label": "Linux 电脑端"},
]
APP_VALUES = [x["value"] for x in APP_OPTIONS]

# 已经是历史值的旧槽位名：只用于界面上把老配置显示成中文（不再作为可选项）。
REMOVED_APPS = {
    "qandroid": "115管理(Android端)", "qios": "115管理(iOS端)", "qipad": "115管理(iPad端)",
    "android": "115(Android端)", "ios": "115(iOS端)", "bandroid": "115生活(Android端)",
}

# 上传模式
# rapid_only：只用秒传 —— 未命中就排队等，隔一段时间再发一次校验请求，永不普通上传。
#             115 的秒传是全站 hash 索引，热门片源通常过一阵就有人传上云，届时直接命中、零上行。
# rapid_then_upload：秒传优先，重试耗尽后转普通上传（分块 + 断点续传）。
UPLOAD_MODES: list[dict] = [
    {"value": "rapid_only", "label": "仅秒传（不消耗上行流量）"},
    {"value": "rapid_then_upload", "label": "秒传优先，超时后普通上传"},
]
UPLOAD_MODE_LABELS = {x["value"]: x["label"] for x in UPLOAD_MODES}


def normalize_upload_mode(raw) -> str:
    """upload.mode 归一：只有**明确**写了 rapid_then_upload 才会真传（费上行流量）。

    空值 / null / 拼写错误一律按 rapid_only（只秒传、永不普通上传）——
    原来回落到 rapid_then_upload，一个想「只秒传」的人写错一个字就开始消耗上行。
    """
    v = str(raw or "").strip().lower()
    return "rapid_then_upload" if v == "rapid_then_upload" else "rapid_only"


def has_cookie(cfg: dict) -> bool:
    """有没有可用的 115 cookie（只看非空，不校验是否过期）。"""
    return bool(str(((cfg or {}).get("p115") or {}).get("cookie") or "").strip())


def app_label(value: str) -> str:
    for item in APP_OPTIONS:
        if item["value"] == value:
            return item["label"]
    return REMOVED_APPS.get(value, value)


DEFAULTS: dict = {
    "p115": {"cookie": "", "app": "115ipad", "cookie_from": ""},
    "paths": {"source": "/media/source", "target_root": "/UPILOT-mini", "map": []},
    "scan": {
        "interval_seconds": 30,
        "stable_rounds": 2,
        "min_size_mb": 0,
        # 只处理这些扩展名；留空列表 [] 表示不过滤（全都要）
        "include_suffixes": [
            ".mkv", ".mp4", ".ts", ".m2ts", ".mts", ".avi", ".mov", ".wmv",
            ".flv", ".rmvb", ".iso", ".vob", ".mpg", ".mpeg", ".divx", ".webm",
        ],
        # 相对监控根目录的路径片段，命中则整棵子树跳过（例如 ["@eaDir", "extras"]）
        "exclude_dirs": [],
        "ignore_suffixes": [".!qb", ".part", ".tmp", ".downloading", ".crdownload", ".aria2"],
    },
    "upload": {
        # rapid_only = 只用秒传（云端有同 hash 才收，永不普通上传）
        # rapid_then_upload = 秒传优先，重试耗尽后转普通上传（断点续传）
        "mode": "rapid_only",
        "small_file_mb": 10,
        "partsize_mb": 10,
        "concurrency": 2,
        "init_min_interval": 0.5,
        "transient_retries": 2,
        "conflict_strategy": "overwrite",
        # 传完就删掉监控目录里的本地源文件（破坏性，默认关）
        "delete_after_upload": False,
        # 洗版（重下同集不同版本）后，云端同一文件夹里同一集只留最新那份（旧的进 115 回收站，
        # 可恢复；本地文件从不删）。默认开。判「同一集」只看季集号（S01E01 / 1x01 / 第1集 / EP01…），
        # **扩展名不参与**：S01E01.mkv 和 S01E01.mp4 是同一集；画质/字幕组标签也不参与。
        # 「最新」= 后下载的那份（本地 mtime，其次首次入库时间），对不上本地记录才用云端上传时间。
        "cleanup_previous_versions": True,
        # 只记日志、不真删：先观察一阵「它想删什么」，放心了再关掉
        "cleanup_dry_run": False,
        # 同一集的剧名怎么比：auto（季集号相同 + 剧名有共同词才算同一集，默认，
        # 一个文件夹里有多部剧也不会误删）/ ignore（只看季集号，一个文件夹一部剧时用）/ same（剧名必须一样）
        "cleanup_title_match": "auto",
        # 单次最多删几个：同集旧版本超过这个数就不动手（防命名意外导致批量误删）
        "cleanup_max_delete": 3,
        # 分块上传用的阿里云 OSS 地址。115 换了存储桶区域时改这里即可，不用等发版。
        "oss_endpoint": "https://oss-cn-shenzhen.aliyuncs.com",
        # 普通上传（分块）的单文件大小上限（GiB），超过的直接判「错误」而不是传到一半被拒。
        # 115 官方 VIP 说明页：体验/月费/年费 VIP 单文件最大 115GB（原石用户 5GB、尝鲜 15GB）。
        # https://vip.115.com/?ac=information&ct=info   0 = 不限制。秒传不受影响。
        "max_file_gb": 115,
    },
    "retry": {"interval_seconds": 60, "max_count": 5, "max_hours": 12,
              "long_interval_seconds": 900,
              # 仅 rapid_only：长间隔按「第一次未命中至今」逐级放慢（只会更慢，不会更快）。
              # 默认：头 24 小时按 long_interval_seconds（15 分钟），满 24 小时每 1 小时，
              # 满 7 天每 6 小时。设成 [] 恢复旧行为（永远按 long_interval_seconds）。
              "long_backoff": [{"after_hours": 24, "interval_seconds": 3600},
                               {"after_hours": 168, "interval_seconds": 21600}]},
    "notify": {
        # 秒传命中 / 分块上传完成后，POST 一个事件给别的程序。默认按 CloudDrive2 的
        # file_notify 契约发，symedia 的「链接同步（Webhook 模式）」就认这个格式：
        #   POST {url}?{query}
        #   {"device_name":…,"event_category":"file","event_name":"notify",
        #    "event_time":…,"send_time":…,"data":[{"action":"create","is_dir":"false",
        #    "source_file":"<path_prefix + 115 路径>","destination_file":""}]}
        "enabled": False,
        "url": "",
        "query": "",
        # 115 网盘路径 → 对方视角：symedia 认 CD2 挂载路径（它的标准挂载就是这个），
        # 一般不用改。填好后 /TVs/x.mkv → /CloudNAS/CloudDrive/115open/TVs/x.mkv
        "path_prefix": "/CloudNAS/CloudDrive/115open",
        "auth": "",                  # 可选：Basic xxx / Bearer xxx
        "on": "rapid_hit",           # rapid_hit | uploaded | both
        "timeout": 20,               # symedia 收到后会先建 strm 再回执，给宽一点
        "retries": 2,
    },
    "state": {"db": "/config/state.db"},
    "http": {
        "enabled": True,
        "host": "0.0.0.0",
        "port": 9844,
        # 登录页底部显示的对外地址（可选，空 = 不显示）。面板上有这一项，
        # DEFAULTS 里补上，免得 form_payload 每次都要靠 _dig 兜底读空串。
        "public_url": "",
        # 主循环心跳超过这么多秒没更新，/health 就返回 503（容器变 unhealthy）。
        # 正常情况下等待期间每 0.5 秒更新一次，一轮扫描+派发通常不到几秒；
        # 给 10 分钟是为了网络挂载上的大目录扫描不被误判。
        "health_stall_seconds": 600,
        # 反代/暴露到内网时打开：页面与 /api/* 需要 HTTP Basic 或 ?token=…
        # /health 始终放行（容器 HEALTHCHECK 在容器内直连）
        "auth": {"enabled": False, "mode": "basic", "username": "admin",
                 "password": "", "session_hours": 72,
                 # 挂在反向代理后面才打开：这时才信任 X-Real-IP / X-Forwarded-For
                 # 作为「来源」用于登录限速。默认关 —— 这两个头客户端可伪造，
                 # 无条件信任会让限速失效（换头即绕过）。
                 "trust_forwarded_ip": False},
    },
    "log_level": "INFO",
}


def _merge(base: dict, over: dict) -> dict:
    out = dict(base)
    for k, v in (over or {}).items():
        if isinstance(v, dict) and isinstance(out.get(k), dict):
            out[k] = _merge(out[k], v)
        else:
            out[k] = v
    return out


class ConfigError(Exception):
    """启动时配置没法用。str(self) 已经是给用户看的中文说明（可能有多行）。"""


_SECTION_LABELS = {
    "paths": "目录设置（paths）",
    "p115": "115 账号（p115）",
    "scan": "扫描（scan）",
    "upload": "上传（upload）",
    "retry": "重试（retry）",
    "http": "网页面板（http）",
    "notify": "通知（notify）",
    "state": "状态库（state）",
}


def _field_by_key(key: str) -> dict | None:
    for group in FIELD_GROUPS:
        for field in group["fields"]:
            if field["key"] == key:
                return field
    return None


def _field_name(key: str) -> str:
    field = _field_by_key(key)
    return f"{field['label']}（{key}）" if field else key


def inspect_config(cfg: dict) -> tuple[list[str], list[str]]:
    """启动前检查配置。返回 (错误, 警告)；有错误就不该启动。"""
    errors: list[str] = []
    warnings: list[str] = []
    if not isinstance(cfg, dict):
        return ["配置的顶层应该是一组键值，现在不是。"], warnings

    for key, label in _SECTION_LABELS.items():
        val = cfg.get(key)
        if val is not None and not isinstance(val, dict):
            errors.append(f"{label} 应该是一组设置，不能写成 {type(val).__name__}。")

    # 面板字段的类型和范围（与设置页同一套规则）
    for group in FIELD_GROUPS:
        for field in group["fields"]:
            key = field["key"]
            raw = _dig(cfg, key, default=None)
            if raw is None:
                continue
            typ = field["type"]
            name = _field_name(key)
            if typ in ("int", "float"):
                try:
                    num = float(raw)
                except (TypeError, ValueError):
                    errors.append(f"{name} 应该是数字，现在是 {raw!r}。")
                    continue
                if not math.isfinite(num):
                    errors.append(f"{name} 不能是无穷大或非数字。")
                    continue
                if typ == "int" and abs(num - int(num)) > 1e-9:
                    errors.append(f"{name} 应该是整数，现在是 {raw!r}。")
                    continue
                lo, hi = field.get("min"), field.get("max")
                # 超出设置页范围先警告；只有真会跑不起来的值才阻止启动
                # （比如扫描间隔 0 会空转，同时处理 0 个文件会卡住）。
                hard = None
                if key == "scan.interval_seconds" and num < 1:
                    hard = f"{name} 至少是 1 秒，现在是 {raw}。"
                elif key == "scan.stable_rounds" and num < 1:
                    hard = f"{name} 至少是 1，现在是 {raw}。"
                elif key == "upload.concurrency" and num < 1:
                    hard = f"{name} 至少是 1，现在是 {raw}。"
                elif key == "http.port" and not (1 <= num <= 65535):
                    hard = f"{name} 应在 1 到 65535 之间，现在是 {raw}。"
                elif key == "scan.min_size_mb" and num < 0:
                    hard = f"{name} 不能是负数，现在是 {raw}。"
                if hard:
                    errors.append(hard)
                else:
                    if lo is not None and num < lo:
                        warnings.append(f"{name} 建议至少是 {lo}，现在是 {raw}，仍会启动。")
                    if hi is not None and num > hi:
                        warnings.append(f"{name} 建议不超过 {hi}，现在是 {raw}，仍会启动。")
            elif typ == "bool":
                if isinstance(raw, bool):
                    continue
                if isinstance(raw, (int, float)) and raw in (0, 1):
                    continue
                if isinstance(raw, str) and raw.strip().lower() in (
                    "true", "false", "yes", "no", "on", "off", "1", "0",
                ):
                    continue
                errors.append(f"{name} 应该是 true 或 false，现在是 {raw!r}。")
            elif typ == "list":
                if isinstance(raw, str):
                    # 面板允许逗号分隔；手写配置写成一行也可以
                    continue
                if not isinstance(raw, list) or any(isinstance(x, (dict, list)) for x in raw):
                    errors.append(f"{name} 应该是一串文字（列表或逗号分隔），现在格式不对。")
            elif typ == "select":
                allowed = [str(o["value"]) for o in (field.get("options") or [])]
                if allowed and str(raw).strip() not in allowed:
                    # 上传方式写错会按「只秒传」处理，不算致命；其它选项也先警告
                    warnings.append(
                        f"{name} 的值 {raw!r} 不在可选范围（{' / '.join(allowed)}），"
                        f"程序会按默认值处理。"
                    )
            elif typ == "map":
                if not isinstance(raw, list):
                    errors.append(f"{name} 应该是列表，每一项包含 from 和 to。")
                    continue
                for i, item in enumerate(raw, 1):
                    if not isinstance(item, dict) or "from" not in item or "to" not in item:
                        errors.append(f"{name} 第 {i} 条格式不对，需要同时有 from 和 to。")

    src = str(_dig(cfg, "paths.source", "") or "").strip()
    if not src:
        errors.append("没有指定监控目录（paths.source）。请在配置里填，或设环境变量 UPILOT_SOURCE。")
    elif not os.path.isdir(src):
        warnings.append(f"监控目录还不存在：{src}。目录挂上来之前不会处理文件。")

    db = _dig(cfg, "state.db", None)
    if db is not None and not isinstance(db, str):
        errors.append(f"状态库路径（state.db）应该是文字路径，现在是 {type(db).__name__}。")

    cookie = str(_dig(cfg, "p115.cookie", "") or "").strip()
    cookie_from = str(_dig(cfg, "p115.cookie_from", "") or "").strip()
    if not cookie and not cookie_from:
        warnings.append("还没有 115 登录凭证（p115.cookie 为空）。可以在面板里粘贴，或设置环境变量 P115_COOKIE。")
    return errors, warnings


def startup_warnings(cfg: dict) -> list[str]:
    """load() 通过后，启动时需要打出来的警告（监控目录还不在、还没填 cookie 等）。"""
    _errors, warnings = inspect_config(cfg)
    return warnings


def ensure_config() -> Path:
    """首次启动：把示例配置复制到 /config/config.yaml。"""
    if not CONFIG_PATH.exists():
        CONFIG_PATH.parent.mkdir(parents=True, exist_ok=True)
        if EXAMPLE_PATH.exists():
            shutil.copyfile(EXAMPLE_PATH, CONFIG_PATH)
        else:
            CONFIG_PATH.write_text(yaml.safe_dump(DEFAULTS, allow_unicode=True), encoding="utf-8")
    _chmod_private(CONFIG_PATH)
    return CONFIG_PATH


def _fix_yaml_on(user: dict) -> None:
    """YAML 1.1 把不带引号的键 `on` 读成布尔 True：手写的 `on: both` 会落到键 True 上，
    程序查 "on" 时只拿到默认值。这里还原成字符串键。

    两个键都在（旧版面板保存过的文件）时，以带引号的 'on' 为准：那是面板写的，
    也是这些文件一直以来实际生效的值。
    """
    notify = user.get("notify")
    if isinstance(notify, dict) and True in notify:
        value = notify.pop(True)
        notify.setdefault("on", value)


def load() -> dict:
    """读配置。格式不对或关键项无法使用时抛 ConfigError（中文说明，不带 traceback）。

    与 save() 共用同一把锁：Linux 上 POSIX rename 是原子的（读者拿旧 inode，
    不受写者影响），所以生产环境其实不需要；但 Windows 上「目标文件正被打开」
    会让 os.replace 报 WinError 5 —— 开发/测试环境会随机失败。加锁代价可忽略，
    两个平台都确定。
    """
    with _SAVE_LOCK:
        ensure_config()
        try:
            with open(CONFIG_PATH, encoding="utf-8") as f:
                user = yaml.safe_load(f)
        except yaml.YAMLError as exc:
            raise ConfigError(
                f"配置文件 {CONFIG_PATH} 不是合法的 YAML，请检查缩进和标点。\n细节：{exc}"
            ) from exc
        except OSError as exc:
            raise ConfigError(f"读不了配置文件 {CONFIG_PATH}：{exc}") from exc
    if user is None:
        user = {}
    if not isinstance(user, dict):
        raise ConfigError(
            f"配置文件 {CONFIG_PATH} 的顶层应该是一组键值，现在是 {type(user).__name__}。"
        )
    _fix_yaml_on(user)
    cfg = _merge(DEFAULTS, user)
    for key, label in _SECTION_LABELS.items():
        if not isinstance(cfg.get(key), dict):
            raise ConfigError(f"{label} 应该是一组设置，请检查 {CONFIG_PATH}。")

    env_cookie = os.environ.get("P115_COOKIE", "").strip()
    if env_cookie:
        cfg["p115"]["cookie"] = env_cookie
    env_src = os.environ.get("UPILOT_SOURCE", "").strip()
    if env_src:
        cfg["paths"]["source"] = env_src
    env_target = os.environ.get("UPILOT_TARGET_ROOT", "").strip()
    if env_target:
        cfg["paths"]["target_root"] = env_target

    errors, _warnings = inspect_config(cfg)
    if errors:
        raise ConfigError(
            "配置有问题，没法启动：\n"
            + "\n".join(f"- {e}" for e in errors)
            + f"\n请检查 {CONFIG_PATH}。"
        )
    return cfg


def load_cookie_from(path: str) -> str:
    """从别的程序的配置文件里抠出 115 cookie（例如 symedia 的 config.yaml）。

    支持 yaml / json；递归找「看起来是 115 cookie」的内容：字符串里同时含 UID= 和 CID=
    （或含 SEID=），或者是形如 {UID:…, CID:…, SEID:…} 的字典 —— 后者会拼成 cookie 串。
    找不到返回空串（调用方据此跳过，不会把配置写坏）。
    """
    text = Path(path).read_text(encoding="utf-8", errors="replace")
    data = None
    try:
        data = yaml.safe_load(text)
    except Exception:  # noqa: BLE001
        try:
            data = json.loads(text)
        except Exception:  # noqa: BLE001
            data = None
    hits: list[str] = []

    def walk(o):
        if isinstance(o, dict):
            for v in o.values():
                walk(v)
        elif isinstance(o, list):
            for v in o:
                walk(v)
        elif isinstance(o, str) and "UID=" in o and ("CID=" in o or "SEID=" in o):
            hits.append(o.strip())

    def walk_dict(o):
        if isinstance(o, dict):
            keys = {str(k) for k in o}
            if {"UID", "CID"} <= keys or "SEID" in keys:
                parts = [f"{k}={o[k]}" for k in ("UID", "CID", "SEID", "KID") if k in o]
                if parts:
                    hits.append("; ".join(parts))
                    return
            for v in o.values():
                walk_dict(v)
        elif isinstance(o, list):
            for v in o:
                walk_dict(v)

    if data is not None:
        walk(data)
        if not hits:
            walk_dict(data)
    if not hits:      # 兜底：直接在文本里找（配置文件语法怪时也能救）
        m = re.search(r"UID=[^\s\"']{2,}?(?:;\s*(?:CID|KID|SEID)=[^\"']+)+", text)
        if m:
            hits.append(m.group(0).strip())
    return hits[0] if hits else ""


def _atomic_write_text(path: Path, body: str, *, backup: bool = True) -> None:
    """原子写 + 收紧权限 +（可选）留一份 .bak。**调用方负责持 _SAVE_LOCK**。

    为什么必须原子：config.yaml 是唯一正本，里面是 cookie / 面板密码 / notify 凭据。
    直接 write_text 覆盖正本，写入途中断电、OOM kill 或磁盘满就会留下半截文件 ——
    凭据全丢、服务起不来。mkstemp + os.replace 保证读者要么看到旧的、要么看到新的。
    """
    backup_path = path.parent / (path.name + ".bak")
    fd, tmp_name = tempfile.mkstemp(prefix=path.name + ".", suffix=".tmp",
                                    dir=str(path.parent))
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(body)
        # .tmp 里已经是完整凭据，别等 os.replace 之后才收紧
        _chmod_private(tmp)
        if backup and path.exists():
            shutil.copyfile(path, backup_path)
            # shutil.copyfile 用默认 umask 建新文件（通常 644），并把 cookie /
            # 面板密码 / notify 凭据一起复制进去 —— 备份比正本还宽松，
            # 同机其他进程能直接读到。必须跟着收紧。
            _chmod_private(backup_path)
        os.replace(tmp, path)
    except BaseException:
        # 失败就别留垃圾（临时文件里是完整凭据）
        try:
            tmp.unlink()
        except OSError:
            pass
        raise
    _chmod_private(path)


def save_cookie(cookie: str) -> None:
    """把 cookie 写回配置（仅替换 p115.cookie 一行，保留注释）。

    走与 save() 同一把锁 + 原子写：这个函数原本是 read_text → 改行 → write_text
    直接覆盖正本，既没锁、也不是原子替换（实测 inode 不变 = 原地改写）。它与面板
    保存走的是不同路径（本函数只在 `main.py login` 里被调用，是另一个进程），
    所以并发概率低；但**非原子写正本**的风险与并发无关 —— 写入途中进程被 kill 或
    磁盘满，config.yaml 会只剩半截，cookie / 面板密码 / notify 凭据一起丢。
    """
    with _SAVE_LOCK:
        ensure_config()
        path = CONFIG_PATH
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        # YAML 双引号标量与 JSON 字符串语法兼容：json.dumps 会把 cookie 里的
        # 反斜杠 / 引号正确转义，直接 f'"{cookie}"' 拼则会把配置写坏。
        quoted = json.dumps(cookie, ensure_ascii=False)
        out, hit = [], False
        for line in lines:
            if line.strip().startswith("cookie:"):
                out.append(f"  cookie: {quoted}")
                hit = True
            else:
                out.append(line)
        if not hit:
            out.insert(1, f"  cookie: {quoted}")
        _atomic_write_text(path, "\n".join(out) + "\n")


# ---------------- 界面可编辑配置（设置页据此渲染，后端据此校验） ----------------

MASK = "••••••••"

# 文案约定：标签用名词短语（「扫描间隔」而不是「多久看一眼文件夹」），单位放进 unit
# 由前端显示在输入框尾部；说明只补标签说不清的那一点，一句话、书面语、不口语化。
FIELD_GROUPS: list[dict] = [
    {"title": "目录", "fields": [
        {"key": "paths.source", "label": "监控目录", "type": "text",
         "placeholder": "/media/source",
         "hint": "容器内的挂载路径，需与 compose 中卷映射的容器端保持一致"},
        {"key": "paths.target_root", "label": "115 默认目录", "type": "text",
         "placeholder": "/UPILOT-mini",
         "hint": "未命中映射规则的文件按原目录结构存放于此，缺失的目录会自动创建"},
        {"key": "paths.map", "label": "目录映射", "type": "map", "rows": 7,
         "hint": "每行一条：本地子目录 => 115 目录。其下结构原样保留，多条命中时取最具体的一条"},
    ]},
    {"title": "115 账号", "fields": [
        {"key": "p115.cookie", "label": "Cookie", "type": "secret",
         "hint": "从浏览器或其他工具复制后粘贴，保存即生效"},
        {"key": "p115.cookie_from", "label": "Cookie 同步来源", "type": "text",
         "placeholder": "/symedia-config/config.yaml",
         "hint": "可选。指向其他程序的配置文件，对方更新 Cookie 后自动同步"},
        {"key": "p115.app", "label": "登录终端", "type": "select",
         "options": APP_OPTIONS,
         "hint": "建议选择日常不用的终端，避免与其他设备的登录互相顶替"},
    ]},
    {"title": "扫描", "fields": [
        {"key": "scan.interval_seconds", "label": "扫描间隔", "type": "int", "unit": "秒",
         "min": 2, "max": 86400,
         "hint": "默认 30 秒，间隔越短发现新文件越快"},
        {"key": "scan.stable_rounds", "label": "稳定判定", "type": "int", "unit": "次", "min": 1, "max": 20,
         "hint": "文件大小连续多次不变才开始处理，避免处理下载中的文件。默认 2"},
        {"key": "scan.min_size_mb", "label": "最小文件", "type": "float", "unit": "MB", "min": 0,
         "hint": "小于该大小的文件将被忽略，0 表示不限"},
        {"key": "scan.include_suffixes", "label": "包含的扩展名", "type": "list",
         "placeholder": ".mkv, .mp4",
         "hint": "逗号分隔，留空表示全部类型"},
        {"key": "scan.exclude_dirs", "label": "排除的目录", "type": "list",
         "placeholder": "Sample, @eaDir",
         "hint": "按目录名匹配，命中的目录整个跳过"},
        {"key": "scan.ignore_suffixes", "label": "临时文件扩展名", "type": "list",
         "hint": "下载器的未完成文件，扫描时忽略，通常无需修改"},
    ]},
    {"title": "上传", "fields": [
        {"key": "upload.mode", "label": "上传模式", "type": "select", "options": UPLOAD_MODES,
         "hint": "「仅秒传」只发校验请求，不产生上行流量；未命中时定期重新校验"},
        {"key": "upload.concurrency", "label": "并发数", "type": "int", "min": 1, "max": 8,
         "hint": "默认 2，带宽紧张时可调为 1"},
        {"key": "upload.small_file_mb", "label": "小文件直传阈值", "type": "float", "unit": "MB", "min": 0,
         "hint": "低于该大小直接上传、不等秒传；仅「秒传优先」模式有效"},
        {"key": "upload.conflict_strategy", "label": "同名文件", "type": "select",
         "options": [{"value": "overwrite", "label": "覆盖旧文件"},
                     {"value": "rename", "label": "保留两者，新文件重命名"},
                     {"value": "skip", "label": "保留旧文件，跳过新文件"}],
         "hint": "暂未生效：遇到同名文件时 115 会自动重命名"},
        {"key": "upload.delete_after_upload", "label": "完成后删除本地文件", "type": "bool",
         "danger_note": "删除后无法恢复，请确认下载器已不再需要该文件",
         "hint": "释放监控目录空间；只删文件，保留目录结构"},
        {"key": "upload.cleanup_previous_versions", "label": "洗版时仅保留最新版本", "type": "bool",
         "danger_note": "会删除 115 上的旧文件（移入回收站，可恢复）",
         "hint": "同一集重新下载后，旧版本移入 115 回收站。文件名或格式不同也视为同一集"},
        {"key": "upload.cleanup_dry_run", "label": "洗版演练模式", "type": "bool",
         "hint": "只在日志中记录将删除的文件，不实际删除，适合先观察一段时间"},
        {"key": "upload.cleanup_title_match", "label": "同剧判定方式", "type": "select",
         "options": [{"value": "auto", "label": "季集号相同且剧名相近（默认）"},
                     {"value": "ignore", "label": "仅比对季集号"},
                     {"value": "same", "label": "剧名须完全一致"}],
         "advanced": True,
         "hint": "新旧版本剧名差异较大（如中英文名）时可选「仅比对季集号」，前提是每个目录只放一部剧"},
        {"key": "upload.cleanup_max_delete", "label": "单次洗版删除上限", "type": "int",
         "unit": "个", "min": 1, "max": 50, "advanced": True,
         "hint": "待删旧版本超过该数量时整体跳过，防止误删。默认 3"},
        {"key": "upload.partsize_mb", "label": "分块大小", "type": "int", "unit": "MB", "min": 1, "max": 512,
         "advanced": True, "hint": "普通上传时的分块大小，通常无需修改"},
        {"key": "upload.init_min_interval", "label": "请求最小间隔", "type": "float", "unit": "秒", "min": 0,
         "advanced": True, "hint": "降低请求频率以免触发 115 限流，通常无需修改"},
        {"key": "upload.transient_retries", "label": "网络错误重试", "type": "int", "unit": "次",
         "min": 0, "max": 10, "advanced": True},
    ]},
    {"title": "秒传重试", "fields": [
        {"key": "retry.interval_seconds", "label": "初始间隔", "type": "int", "unit": "秒",
         "min": 1, "max": 86400,
         "hint": "每次重试仅发送校验请求，不传输文件数据"},
        {"key": "retry.max_count", "label": "初始阶段次数", "type": "int", "unit": "次", "min": 0, "max": 100,
         "hint": "达到次数后转入下方的长间隔"},
        {"key": "retry.long_interval_seconds", "label": "长间隔", "type": "int", "unit": "秒",
         "min": 1, "max": 86400,
         "hint": "默认 900 秒，等待越久频率越低（1 天后每小时、7 天后每 6 小时）"},
        {"key": "retry.max_hours", "label": "最长等待", "type": "float", "unit": "小时", "min": 0,
         "hint": "超时后转为普通上传；仅「秒传优先」模式有效"},
    ]},
    {"title": "入库通知", "fields": [
        {"key": "notify.enabled", "label": "启用通知", "type": "bool",
         "hint": "上传完成后通知 symedia 等程序，即时生成 STRM 等媒体文件"},
        {"key": "notify.on", "label": "触发时机", "type": "select",
         "options": [{"value": "rapid_hit", "label": "秒传成功时（推荐）"},
                     {"value": "uploaded", "label": "普通上传完成时"},
                     {"value": "both", "label": "两者都通知"}],
         "hint": "「仅秒传」模式下选择第一项即可"},
        {"key": "notify.url", "label": "symedia 地址", "type": "text",
         "placeholder": "http://172.17.0.1:8095",
         "hint": "只填协议、主机和端口，接口路径与参数会自动补全"},
        {"key": "notify.path_prefix", "label": "路径前缀", "type": "text", "advanced": True,
         "hint": "对方看到的文件路径开头，默认匹配 symedia 的标准挂载"},
        {"key": "notify.query", "label": "附加参数", "type": "text", "advanced": True,
         "hint": "附加在请求地址后的固定参数，留空使用默认值"},
        {"key": "notify.auth", "label": "认证信息", "type": "secret", "advanced": True,
         "hint": "对方启用认证时填写，如 Basic xxxxx"},
        {"key": "notify.timeout", "label": "超时", "type": "float", "unit": "秒", "min": 1, "max": 120,
         "advanced": True, "hint": "超时同样视为已送达，不会重复发送"},
        {"key": "notify.retries", "label": "失败重试", "type": "int", "unit": "次", "min": 0, "max": 5,
         "advanced": True},
    ]},
    {"title": "网页面板", "fields": [
        {"key": "http.enabled", "label": "启用网页面板", "type": "bool", "restart": True,
         "hint": "关闭后需修改配置文件并重启容器才能重新打开"},
        {"key": "http.auth.enabled", "label": "访问需要登录", "type": "bool"},
        {"key": "http.auth.mode", "label": "登录方式", "type": "select",
         "options": [{"value": "form", "label": "登录页（推荐）"},
                     {"value": "basic", "label": "浏览器认证弹窗（Basic Auth）"}]},
        {"key": "http.auth.username", "label": "用户名", "type": "text"},
        {"key": "http.auth.password", "label": "密码", "type": "secret",
         "hint": "修改后所有已登录的浏览器需要重新登录"},
        {"key": "http.auth.session_hours", "label": "登录有效期", "type": "int", "unit": "小时",
         "min": 1, "max": 8760},
        {"key": "http.auth.trust_forwarded_ip", "label": "信任反向代理的来源 IP",
         "type": "bool", "advanced": True,
         "hint": "仅在反向代理之后开启；直连时开启会使登录限速失效"},
        {"key": "http.port", "label": "端口", "type": "int", "min": 1, "max": 65535, "restart": True,
         "hint": "默认 9844；修改后 compose 中的端口映射也需同步调整"},
        {"key": "http.public_url", "label": "公开地址", "type": "text", "advanced": True,
         "placeholder": "https://up.example.com",
         "hint": "可选，显示在登录页底部"},
        {"key": "http.host", "label": "监听地址", "type": "text", "restart": True, "advanced": True,
         "hint": "0.0.0.0 表示监听所有网卡，通常无需修改"},
    ]},
    {"title": "日志", "fields": [
        {"key": "log_level", "label": "日志级别", "type": "select", "restart": True,
         "options": [{"value": "DEBUG", "label": "调试（DEBUG）"},
                     {"value": "INFO", "label": "常规（INFO，推荐）"},
                     {"value": "WARNING", "label": "警告（WARNING）"},
                     {"value": "ERROR", "label": "错误（ERROR）"}]},
    ]},
]

RELOAD_KEYS = {"p115.cookie", "p115.app"}          # 改了要重建 115 客户端
# 这几段是 Uploader / Notifier 构造时读的：改了就顺手重建，免得非要重启容器才生效
RELOAD_PREFIXES = ("notify.", "upload.", "retry.")
# http.enabled 只在 serve() 启动时读一次，改了必须重建容器（和 host/port 同类）
RESTART_KEYS = {"http.enabled", "http.host", "http.port", "log_level"}


def _dig(data: dict, key: str, default=None):
    cur = data
    for part in key.split("."):
        if not isinstance(cur, dict) or part not in cur:
            return default
        cur = cur[part]
    return cur


def _plant(data: dict, key: str, value) -> None:
    parts = key.split(".")
    cur = data
    for part in parts[:-1]:
        nxt = cur.get(part)
        if not isinstance(nxt, dict):
            nxt = {}
            cur[part] = nxt
        cur = nxt
    cur[parts[-1]] = value


def find_field(key: str) -> dict | None:
    return _field_by_key(key)


def coerce(field: dict, raw) -> object:
    """按字段类型把界面传来的值转成配置里的真实类型，顺带做范围校验。"""
    kind = field["type"]
    label = field.get("label") or field["key"]
    if kind == "bool":
        if isinstance(raw, bool):
            return raw
        return str(raw).strip().lower() in ("1", "true", "on", "yes", "是")
    if kind in ("int", "float"):
        text = str(raw).strip()
        if not text:
            raise ValueError(f"{label}：请填数字")
        try:
            as_float = float(text)
        except ValueError as exc:
            raise ValueError(f"{label}：请填数字") from exc
        # inf / nan 必须在这里挡掉，两重原因：
        #   1) 落进配置后会让所有比较失效 —— 实测把 `scan.min_size_mb` 填成 inf，
        #      `st.st_size < min_bytes` 恒真，**每个文件都被静默跳过**（0 个入队），
        #      界面看不出任何错误，只是「什么也不再上传」；nan 则相反（比较恒 False
        #      ⇒ 等于不设限）。
        #   2) `int(float('inf'))` 抛的是 **OverflowError**，而 webui 只 catch
        #      ValueError ⇒ 保存时变成未处理异常（500/断连），而不是友好提示。
        # 顺带把 int 的转换异常统一成 ValueError，别让别的数值异常漏到 webui。
        try:
            finite = math.isfinite(as_float)
        except TypeError:                    # 理论上不会发生，防外部传入怪对象
            finite = False
        if not finite:
            raise ValueError(f"{label}：请填有限数字")
        try:
            value = as_float if kind == "float" else int(as_float)
        except (ValueError, OverflowError) as exc:
            raise ValueError(f"{label}：请填数字") from exc
        lo, hi = field.get("min"), field.get("max")
        if lo is not None and value < lo:
            raise ValueError(f"{label}：最小 {lo}")
        if hi is not None and value > hi:
            raise ValueError(f"{label}：最大 {hi}")
        return value
    if kind == "list":
        if isinstance(raw, list):
            items = [str(x).strip() for x in raw]
        else:
            items = [x.strip() for x in re.split(r"[,，;；\s]+", str(raw))]
        return [x for x in items if x]
    if kind == "map":
        lines = raw if isinstance(raw, list) else re.split(r"[\r\n]+", str(raw or ""))
        out: list[dict] = []
        for line in lines:
            text = str(line).strip()
            if not text or text.startswith("#"):
                continue
            sep = "=>" if "=>" in text else ("->" if "->" in text else None)
            if sep is None:
                raise ValueError(f"{label}：每行要写成「本机相对路径 => 115 目录」，收到：{text}")
            src, _, dst = text.partition(sep)
            src = src.strip().strip("/").strip("\\")
            dst = dst.strip()
            if not dst:
                raise ValueError(f"{label}：缺少 115 目录 —— {text}")
            if not dst.startswith("/"):
                dst = "/" + dst
            # 拒绝 `..` 段（两边都查）。它不会读宿主机文件（那是本地路径的事），
            # 但会被当成**字面目录名**发给 115：实测 `TVs => /TVs/../../etc` 一路通过
            # coerce → apply_values → 落盘 → 重载，最后算出目标目录
            # `/TVs/../../etc/Show`（`normalize_cloud_path` 只折叠 `/`，不解析 `..`）。
            # 云端于是建出怪目录，而 symedia 按 `/TVs/...` 建 strm
            # ⇒ **文件传上去了却永远不出现在媒体库**，界面上一点提示都没有。
            # 同理 `from` 含 `..` 时前缀永不命中，会静默回落到 target_root。
            if any(seg == ".." for seg in f"{src}/{dst}".split("/")):
                raise ValueError(
                    f"{label}：路径里不能出现 ..（会原样传到云端、建出对不上的目录）—— {text}")
            out.append({"from": src, "to": dst})
        return out
    if kind == "select":
        value = str(raw).strip()
        options = field.get("options") or []
        allowed = [o["value"] if isinstance(o, dict) else str(o) for o in options]
        if allowed and value not in allowed:
            raise ValueError(f"{label}：只能是 {'/'.join(allowed)}")
        return value
    return str(raw).strip()


def apply_values(cfg: dict, values: dict, clear_secrets: list | None = None) -> dict:
    """把界面提交的值写进内存 cfg。密钥类字段留空表示保持原值。

    两阶段：先把所有值校验/规整完，再统一落进 cfg。任一字段非法（coerce 抛
    ValueError）时内存 cfg 保持原样 —— 否则界面会提示「保存失败」，而排在它前面
    的字段其实已经改了内存：磁盘没写、内存变了，容器重启前一直生效，最难排查。

    返回 {"changed": [...], "reload": bool, "restart": bool}
    """
    clear = {str(k) for k in (clear_secrets or [])}
    staged: list[tuple[str, object]] = []
    for key, raw in (values or {}).items():
        field = find_field(key)
        if field is None:
            continue                                    # 白名单之外一律忽略
        if field["type"] == "secret":
            text = str(raw or "").strip()
            if key in clear:
                new: object = ""
            elif text:
                new = text
            else:
                continue                                # 留空 = 不改
        else:
            new = coerce(field, raw)                    # 非法就在这里抛，此时还没动 cfg
        staged.append((key, new))
    changed: list[str] = []
    for key, new in staged:
        if new != _dig(cfg, key):
            _plant(cfg, key, new)
            changed.append(key)
    return {
        "changed": changed,
        "reload": any(k in RELOAD_KEYS or k.startswith(RELOAD_PREFIXES) for k in changed),
        "restart": any(k in RESTART_KEYS for k in changed),
    }


def form_payload(cfg: dict) -> dict:
    """给设置页用的表单结构：密钥类字段只回脱敏状态，不回落明文。"""
    groups = []
    for group in FIELD_GROUPS:
        fields = []
        for field in group["fields"]:
            item = dict(field)
            value = _dig(cfg, field["key"], "")
            if field["type"] == "secret":
                text = str(value or "")
                # 只回答“设没设、多长”，不回任何明文片段
                item.update({"value": "", "set": bool(text), "length": len(text), "mask": MASK if text else ""})
            elif field["type"] == "bool":
                item["value"] = bool(value)
            elif field["type"] == "list":
                item["value"] = ", ".join(str(x) for x in (value or []))
            elif field["type"] == "map":
                item["value"] = "\n".join(
                    f'{str(m.get("from") or "")} => {str(m.get("to") or "")}'
                    for m in (value or []) if isinstance(m, dict))
            else:
                item["value"] = value
            # 按当前配置补一句提示，免得在「仅秒传」模式下白折腾用不到的项；
            # inactive 让前端把整项调淡，一眼就能跳过
            if cfg["upload"].get("mode") == "rapid_only":
                if field["key"] in ("upload.small_file_mb", "retry.max_hours"):
                    item["note"] = "当前为「仅秒传」模式，此项不生效"
                    item["inactive"] = True
            nt = cfg.get("notify") or {}
            if (field["key"] == "notify.on" and nt.get("on") == "uploaded"
                    and cfg["upload"].get("mode") == "rapid_only"):
                item["note"] = "「仅秒传」模式不会普通上传，选此项将收不到通知"
            if field["key"] == "notify.url" and nt.get("enabled") and not nt.get("url"):
                item["note"] = "通知已启用但未填写地址，目前不会发送"
            fields.append(item)
        groups.append({"title": group["title"], "fields": fields})
    return {"groups": groups, "path": str(CONFIG_PATH)}


def _chmod_private(path, mode: int = 0o600) -> None:
    """把含凭据的文件收紧到 600（尽力而为；不支持的文件系统上静默跳过）。"""
    try:
        os.chmod(path, mode)
    except OSError:
        pass


def save(cfg: dict) -> Path:
    """把当前内存配置落盘（原子写 + 保留一份 .bak）。

    并发安全：webui 每个请求一个线程、主循环 cookie 同步一个线程，都会调这里。
    所以 (a) 整段用 _SAVE_LOCK 串行化，(b) 临时文件用 mkstemp 生成**唯一名字**
    （原来是固定的 config.yaml.tmp：一个线程刚写完就被另一个 os.replace 消费掉，
    前者立刻 FileNotFoundError；实测 4 线程并发 613/1000 次抛异常，内容还会撕裂）。
    """
    with _SAVE_LOCK:
        ensure_config()
        path = CONFIG_PATH
        body = ("# 本文件由界面保存生成（字段说明见 config.example.yaml）\n"
                + yaml.safe_dump(cfg, allow_unicode=True, sort_keys=False, default_flow_style=False))
        _atomic_write_text(path, body)
        return path
