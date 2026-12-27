"""115 侧封装：目录（保留相对结构）、秒传、分块上传（断点续传）、节流与瞬态重试。

- 秒传：upload_file_init(filename, filesize, filesha1, read_range_bytes_or_hash, pid)
  判定 reuse is True and state is True 才算命中；file_id 可能为 0，退回 pickcode。
- 目录：fs_makedirs 建整条链拿 cid（内存 + SQLite 双缓存 + 全局锁）
- 分块：P115MultipartUpload(url, path, callback, upload_id) + list_parts 校验断点
  + oss_multipart_upload_part_iter（不能用 iter_upload，它内部 url= 关键字会撞 positional-only）
"""
from __future__ import annotations

import asyncio
import datetime
import errno as _errno
import json
import logging
import os
import random
import time

logger = logging.getLogger("upilot.p115")

# 「瞬态错误」判据（第 46~47 处，实测修正）。
#
# 证据链 = 拆 `p115client` 0.0.9.6.5.1 wheel 全源码（`pip download --python-version 312
# --no-deps`）：`HTTPError` / `urllib.error` / `requests.` 命中数**全为 0**。
# 它实际 `from urllib3_future_request import request`，而 115 的业务错误由
# `check_response()` 转成 **`P115OSError(P115Error, OSError)`** 抛出 ——
# 「稍后再试」的语义全落在 `OSError.errno` 上（其源码 errno 映射：
# EAGAIN=操作过于频繁、EBUSY=忙（115 的复制/移动/删除/还原同时只允许一个）、
# EAUTH=请重新登录/登录失效）。
#
# ⇒ 原先只认 `urllib.error.HTTPError` 的 `is_transient` **从未命中过**（恒 False），
#   瞬态错误一律顶到任务级重试；且旧 `TRANSIENT_HTTP_CODES` 把 **401/403 也算瞬态**
#   —— 认证失败被拒后原地自动重试，方向恰好反了，正是风控最忌讳的行为。
#
# 认证类（EAUTH）**不在**瞬态集合里：登录失效/凭据错误立即上抛，走任务级错误处理。
TRANSIENT_ERRNOS = tuple(
    getattr(_errno, name) for name in (
        "EAGAIN", "EWOULDBLOCK", "EBUSY", "ETIMEDOUT", "ECONNRESET",
        "ECONNABORTED", "EPIPE", "EHOSTUNREACH", "ENETUNREACH", "ENETRESET",
    ) if getattr(_errno, name, None) is not None
)

# 兼容分支：万一将来传输层真换成 urllib，按 HTTP 状态码判；
# **401/403 已剔除** —— 认证失败绝不自动重试。
TRANSIENT_HTTP_CODES = (429, 500, 502, 503, 504)

# 翻目录的硬上限（条目数）。
# 与「页数上限」不同：页数上限会在「服务端单页很小 + 目录很大」时静默截断
# （实测每页 7 条、200 页上限 ⇒ 只读到 1400/3000 就停了），所以这里按**条目数**兜底，
# 并在触顶时明确记 warning —— 截断必须是可见的。
MAX_DIR_ITEMS = 50000

# 视频扩展名与「同一集」识别都在 episode.py（扩展名不参与：同一集的 mkv / mp4 是同一集）。
from episode import (  # noqa: E402
    VIDEO_SUFFIXES, episode_key, parse_episode, titles_compatible, version_score,
)

__all__ = ["VIDEO_SUFFIXES", "episode_key", "RateLimitedError", "is_rate_limited", "is_soft_busy"]


def upload_mark(result) -> str:
    """从 115 的接口响应里取「这条文件在云端的标识」（fid 或 pickcode，有啥取啥）。

    实测：秒传（upload_file_init）返回的是 **pickcode**（形如 abcd0demo0pick001），
    分块完成的 OSS 回调响应里带的是 `pick_code`/`pickcode`、**没有 file_id** ——
    不统一在这里取一次，分块路径落库的标识就是空的，「别删刚上传那条」的护栏会缺一道。
    """
    if not isinstance(result, dict):
        return ""
    data = result.get("data") if isinstance(result.get("data"), dict) else {}
    for cand in (result.get("file_id"), data.get("file_id"),
                 result.get("id"), data.get("id"),
                 result.get("pickcode"), data.get("pickcode"),
                 result.get("pick_code"), data.get("pick_code")):
        if cand not in (None, "", 0, "0"):
            return str(cand)
    return ""


def is_transient(exc: Exception) -> bool:
    """这个异常值不值得「原地等一会儿再试」。

    主判据走 `OSError.errno` —— `p115client` 的异常体系（`P115OSError` 及其子类）
    继承 `OSError`，errno 就是它给的语义：忙 / 操作过于频繁 / 网络抖动 → 软重试
    （`_retry_transient` 里 2/4/8s 退避）；EAUTH / EINVAL / EIO 等 → 立即上抛。

    兼容分支保留 `urllib.error.HTTPError`（万一将来换传输层），但其状态码集合里
    已剔除 401/403。
    """
    if isinstance(exc, OSError) and getattr(exc, "errno", None) in TRANSIENT_ERRNOS:
        return True
    from urllib.error import HTTPError
    return isinstance(exc, HTTPError) and exc.code in TRANSIENT_HTTP_CODES


def is_auth_error(exc: BaseException | None) -> bool:
    """115 登录失效 / cookie 过期 / 被踢下线这类认证错误（沿着 __cause__ 找）。

    p115client 的认证异常是 P115AuthenticationError / P115LoginError，errno = EAUTH。
    按类名和 errno 判，不依赖 import p115client（测试和 dry-run 里没有它）。
    """
    seen = 0
    while exc is not None and seen < 5:
        if any(c.__name__ in ("P115AuthenticationError", "P115LoginError")
               for c in type(exc).__mro__):
            return True
        eauth = getattr(_errno, "EAUTH", None)
        if eauth is not None and getattr(exc, "errno", None) == eauth:
            return True
        exc, seen = exc.__cause__, seen + 1
    return False


# 115 限流 / 风控（全站访问上限），与「秒传未命中」「登录失效」都不同。
#
# 借鉴 MoviePilot 对 115 开放接口的共享冷却：HTTP 429 或返回文案
# 「已达到当前访问上限」时，全体接口进入冷却，而不是把这次失败当成业务结果。
# https://github.com/jxxghp/MoviePilot/blob/72d940b835cf6dae5161d4b66b24dc39ba612ccf/app/modules/filemanager/storages/u115.py
# 冷却时长我们改成「有上限的指数退避 + equal jitter」，避免一次抖动就空等一整小时：
# https://aws.amazon.com/blogs/architecture/exponential-backoff-and-jitter/
#
# 115 业务码（p115client.client.check_response 的映射，0.0.9.7.2）：
#   590075 「操作太频繁，请稍候再试」→ EBUSY  —— 全站限频，算硬限流
#   990009 / 990019 / 990005 / 51012   → EBUSY  —— 上一个复制/删除还没做完，只是忙
#   40110000 「请求异常需要重试」      → EAGAIN —— 单次请求失败，短重试即可
# 后两类走 is_soft_busy，只推迟这一个文件，不把全部上传停掉。
RATE_LIMIT_HTTP = (429, 405)
RATE_LIMIT_TEXT = ("已达到当前访问上限", "访问上限", "操作过于频繁", "操作太频繁", "触发风控")
RATE_LIMIT_ERRNOS = (590075,)
SOFT_BUSY_ERRNOS = (990005, 990009, 990019, 51012, 40110000)
SOFT_BUSY_TEXT = ("尚未执行完成", "类似任务正在处理", "请求异常需要重试")


class RateLimitedError(OSError):
    """115 硬限流 / 风控。不算秒传未命中，也不该在短间隔里原地连试。"""

    def __init__(self, message: str = "115 限流或风控", resp=None):
        super().__init__(_errno.EAGAIN, message)
        self.resp = resp


def _walk_causes(obj: BaseException | None):
    seen, cur, n = set(), obj, 0
    while cur is not None and n < 6 and id(cur) not in seen:
        yield cur
        seen.add(id(cur))
        cur, n = cur.__cause__, n + 1


def _as_mapping(obj):
    if isinstance(obj, dict):
        return obj
    if isinstance(obj, RateLimitedError) and isinstance(obj.resp, dict):
        return obj.resp
    if isinstance(obj, BaseException):
        for a in obj.args:
            if isinstance(a, dict):
                return a
    return None


def _115_code(obj) -> int | None:
    d = _as_mapping(obj)
    if not d:
        return None
    for k in ("errno", "errNo", "errcode", "errCode", "code", "msg_code"):
        v = d.get(k)
        if v in (None, "", "0", 0):
            continue
        try:
            n = int(v)
        except (TypeError, ValueError):
            continue
        if n >= 1000:
            return n
    return None


def _blob(obj) -> str:
    d = _as_mapping(obj)
    parts = [str(obj or "")]
    if d:
        for k in ("error", "message", "msg", "errno"):
            if d.get(k) not in (None, ""):
                parts.append(str(d.get(k)))
    return " ".join(parts)


def is_rate_limited(obj) -> bool:
    """这是不是 115 的硬限流 / 风控（访问上限、429、操作太频繁）。

    命中时调用方应暂停向 115 发请求，且绝不能当成「秒传未命中」去加 retry_count。
    """
    if obj is None:
        return False
    if isinstance(obj, RateLimitedError):
        return True
    items = [obj]
    if isinstance(obj, BaseException):
        items = list(_walk_causes(obj))
    for it in items:
        if isinstance(it, RateLimitedError):
            return True
        code = _115_code(it)
        if code in RATE_LIMIT_ERRNOS:
            return True
        text = _blob(it)
        if any(s in text for s in RATE_LIMIT_TEXT):
            return True
        from urllib.error import HTTPError
        if isinstance(it, HTTPError) and it.code in RATE_LIMIT_HTTP:
            return True
        status = getattr(it, "status", None) or getattr(it, "code", None)
        try:
            if int(status) in RATE_LIMIT_HTTP:
                return True
        except (TypeError, ValueError):
            pass
        d = _as_mapping(it)
        if d:
            for k in ("status_code", "status", "code"):
                try:
                    if int(d.get(k)) in RATE_LIMIT_HTTP:
                        return True
                except (TypeError, ValueError):
                    continue
    return False


def is_soft_busy(obj) -> bool:
    """上一个操作还没做完 / 单次请求要重试：只推迟这一个文件，不停掉全部任务。"""
    if obj is None or is_rate_limited(obj) or (
            isinstance(obj, BaseException) and is_auth_error(obj)):
        return False
    items = [obj]
    if isinstance(obj, BaseException):
        items = list(_walk_causes(obj))
    for it in items:
        if _115_code(it) in SOFT_BUSY_ERRNOS:
            return True
        if any(s in _blob(it) for s in SOFT_BUSY_TEXT):
            return True
        if isinstance(it, OSError) and getattr(it, "errno", None) in (
                _errno.EAGAIN, _errno.EBUSY):
            return True
    return False


def normalize_cloud_path(p: str) -> str:
    """云端路径规范化：合并连续 `/`、丢弃 `.` 与 `..` 段。

    必须解析 `..`（不是只折叠 `/`）。本函数是**发给 115 之前的最后一道**，
    而配置侧有三处能带进 `..`：`paths.map` 的 `to`、`paths.target_root`、
    以及手改过的 config.yaml。原实现只做 `/` 折叠，`..` 会原样打到云端 ——
    实测 `TVs => /TVs/../../etc` 会算出目标目录 `/TVs/../../etc/Show`，
    于是云端建出带 `..` 的怪目录，而 symedia 按正常路径建 strm，
    **文件传上去了却永远不出现在媒体库**，界面上毫无提示。
    退到根再遇到 `..` 就忽略（不越界），保证结果始终是绝对的、不含 `.`/`..`。
    """
    out: list[str] = []
    for seg in (p or "").replace("\\", "/").split("/"):
        if not seg or seg == ".":
            continue
        if seg == "..":
            if out:
                out.pop()
            continue
        out.append(seg)
    return "/" + "/".join(out)


def parse_dir_cid(resp) -> int | None:
    """从 fs_makedirs 的响应里解析目标目录 cid。

    115 同一接口有两种返回形态：
    - 整条路径新建 → data 是路径段列表，最后一段的 id 就是目标目录；
    - 目录已存在（没啥可建）→ data 只有一个 {"file_id": "...", "is_private": "0"}。
    只认第一种的话，同一个目录第二次进来（或目录本来就存在）会直接解析失败，
    线上表现就是「fs_makedirs 无法解析 cid」反复报错。这里按上游
    p115_path._parse_cid_from_response 的顺序做三层兜底。
    """
    if not isinstance(resp, dict) or resp.get("state") is False:
        return None
    data = resp.get("data")
    cands: list = []
    if isinstance(data, list) and data and isinstance(data[-1], dict):
        last = data[-1]
        cands += [last.get("id"), last.get("cid"), last.get("file_id")]
    if isinstance(data, dict):
        cands += [data.get("id"), data.get("cid"), data.get("file_id")]
    cands += [resp.get("id"), resp.get("cid"), resp.get("file_id")]
    for cand in cands:
        if cand is None or cand == "":
            continue
        try:
            return int(cand)
        except (TypeError, ValueError):
            continue
    return None


def resolve_upload_target(file_path: str, source_path: str, target_root: str,
                          mapping: list | None = None) -> str:
    """本地相对目录结构 → 115 目标目录。

    mapping 形如 [{"from": "Anime", "to": "/OtherAnime"}, ...]：按「本机相对路径」的
    最长前缀命中（逐段、大小写敏感），命中就用 to —— 所以支持改名与大小写差异；
    其下结构原样保留。没命中则落到 target_root + 原相对目录。
    """
    root = (target_root or "").rstrip("/").rstrip("\\")
    try:
        rel = os.path.relpath(file_path, source_path)
    except ValueError:
        rel = os.path.basename(file_path)
    if rel.startswith(".."):
        rel = os.path.basename(file_path)
    rel = rel.replace("\\", "/")
    parts = [x for x in os.path.dirname(rel).split("/") if x and x != "."]

    best_n, best_to = -1, None
    for item in (mapping or []):
        if not isinstance(item, dict):
            continue
        src = str(item.get("from") or "").strip().strip("/")
        dst = str(item.get("to") or "").strip()
        if not dst:
            continue
        if not src:
            n = 0
        else:
            segs = [x for x in src.split("/") if x]
            if parts[:len(segs)] != segs:                 # 逐段全等，大小写敏感
                continue
            n = len(segs)
        if n > best_n:
            best_n, best_to = n, dst
    if best_to is not None:
        rest = "/".join(parts[best_n:])
        return normalize_cloud_path(f"{best_to}/{rest}" if rest else best_to)

    if parts:
        joined = "/".join(parts)
        root = f"{root}/{joined}" if root else joined
    return normalize_cloud_path(root)


def _part_field(part: dict, *names: str) -> int:
    for n in names:
        v = part.get(n)
        if v is not None:
            try:
                return int(v)
            except (TypeError, ValueError):
                return 0
    return 0


# 阿里云 OSS 分片上传最多 10000 片。固定 10MB 分块时，超过 97.6 GiB 的文件（4K 原盘
# remux / ISO，115 单文件上限约 115GB）会在第 10001 片被 OSS 拒绝，并且每次续传都卡在
# 同一处。参考 https://github.com/orzogc/fake115uploader/blob/40b9b5a76675e52527bab3e10639198b64facad0/multipart.go
# （大文件按片数切，最多 10000 片）。这里保持配置的分块大小为下限，只在会超片数时放大。
OSS_MAX_PARTS = 10000
_MIB = 1024 * 1024


# 单个分块上传失败（断网 / 对端重置 / 超时）时原地重试的次数与基础等待（秒，指数退避）。
# 原来任何一次失败都冒到任务级：整个上传中止 → 30 秒起退避 → 重新 list_parts → 再续传。
# 一次网络抖动白等半分钟以上。参考 orzogc/fake115uploader 对单个分片原地重试 3 次：
# https://github.com/orzogc/fake115uploader/blob/40b9b5a76675e52527bab3e10639198b64facad0/multipart.go
# 重试之前已经传完的分块（done）保持不动，只从失败的那一块重新读起。
PART_RETRIES = 3
PART_RETRY_DELAY = 2.0


def is_part_retryable(exc: BaseException) -> bool:
    """分块上传中值得原地重试的错误：连接类 / 超时 / is_transient 认定的瞬态。
    取消、认证失败、MultipartUploadAbort 之类一律不重试，直接上抛。"""
    if isinstance(exc, asyncio.CancelledError):
        return False
    if isinstance(exc, (ConnectionError, TimeoutError, asyncio.TimeoutError)):
        return True
    return isinstance(exc, Exception) and is_transient(exc)


def part_size_for(file_size: int, base: int) -> int:
    """分块大小：至少 base；会超过 OSS_MAX_PARTS 片时放大到刚好够（按 1MiB 向上取整）。"""
    base = max(_MIB, int(base))
    need = -(-int(file_size) // OSS_MAX_PARTS)          # ceil
    need = -(-need // _MIB) * _MIB
    return max(base, need)


def resume_prefix(parts: list[dict], partsize: int, file_size: int) -> tuple[list[dict], int]:
    """从云端已传分块里挑出**可以直接沿用**的那一段，返回 (分块列表, 已传字节数)。

    只认从 1 开始、编号连续、每块恰好 partsize 字节的前缀（最后一块可以更短，但那样
    必须正好到文件末尾）。中间缺块、大小对不上的都不沿用 —— 之后的数据按原编号重传
    （OSS 同编号重传会覆盖旧分块）。返回的字节数就是本地文件要 seek 到的偏移。
    """
    ordered = sorted(parts or [], key=lambda p: _part_field(p, "PartNumber", "part_number"))
    keep: list[dict] = []
    skip = 0
    for i, p in enumerate(ordered, start=1):
        if _part_field(p, "PartNumber", "part_number") != i:
            break
        size = _part_field(p, "Size", "size")
        if size == partsize and skip + size <= file_size:
            keep.append(p)
            skip += size
            continue
        if 0 < size < partsize and skip + size == file_size:
            keep.append(p)               # 最后一块（不满 partsize），正好收尾
            skip += size
        break
    return keep, skip


DEFAULT_OSS_ENDPOINT = "https://oss-cn-shenzhen.aliyuncs.com"


def oss_endpoint(cfg: dict) -> str:
    """分块上传的 OSS 地址：取 `upload.oss_endpoint`，没填或不是 http(s) 地址就用默认值。"""
    raw = str(((cfg or {}).get("upload") or {}).get("oss_endpoint") or "").strip().rstrip("/")
    if raw.startswith(("https://", "http://")) and len(raw) > len("https://"):
        return raw
    if raw:
        logger.warning("upload.oss_endpoint 不是 http(s) 地址（%s），改用默认 %s", raw, DEFAULT_OSS_ENDPOINT)
    return DEFAULT_OSS_ENDPOINT


class ProgressThrottle:
    """进度写库节流：距上次写入不足 interval 秒就只记在内存里，不写库。

    分块上传的回调粒度是 64KB，逐次写 SQLite（UPDATE + commit，抢同一把锁）
    在 10GB 文件上是十几万次写入，还会拖慢面板查询。面板本来就是轮询刷新，
    每秒一次足够（与 sha1_of 的进度回写同一口径）；收尾用 force=True 写最终值。
    """

    def __init__(self, write, interval: float = 1.0, cap: float = 99.9):
        self.write = write
        self.interval = interval
        self.cap = cap
        self.last_t = float("-inf")
        self.last_pct: float | None = None

    def update(self, pct: float, force: bool = False) -> None:
        pct = round(min(max(float(pct), 0.0), self.cap), 2)
        if pct == self.last_pct:
            return
        now = time.monotonic()
        if not force and now - self.last_t < self.interval:
            return
        self.write(pct)
        self.last_t = now
        self.last_pct = pct


def _check_business(resp) -> None:
    """115 返回 state:false 时抛对应异常（登录失效 → EAUTH，限频 → EBUSY …）。"""
    if isinstance(resp, dict) and not resp.get("state", True):
        from p115client import check_response
        check_response(resp)


def _parse_upload_init(_, content) -> dict:
    """解上传初始化的响应。和 p115client 自带的解析只差一点：没有 status 的错误正文
    （登录失效、限频）在这里转成异常，否则库里取 resp["status"] 会抛 KeyError，看不出原因。
    """
    raw = bytes(content)
    try:
        resp = json.loads(raw)                       # 网关报错可能是明文 JSON
    except ValueError:                               # 正常响应是加密的
        from p115cipher import ecdh_aes_decrypt
        resp = json.loads(bytes(ecdh_aes_decrypt(raw)))
    if "status" not in resp:
        _check_business(resp)
    return resp


class P115:
    """真实 115 客户端。"""

    def __init__(self, cfg: dict, store):
        from p115client import P115Client

        self.cfg = cfg
        self.store = store
        cookie = (cfg["p115"].get("cookie") or "").strip()
        if not cookie:
            raise RuntimeError("未配置 115 cookie：填 /config/config.yaml 的 p115.cookie，"
                               "或设置环境变量 P115_COOKIE，或先执行 login 子命令扫码登录")
        self.client = P115Client(cookies=cookie, app=cfg["p115"].get("app", "qandroid"),
                                console_qrcode=False)
        self.min_interval = float(cfg["upload"]["init_min_interval"])
        self.transient_retries = int(cfg["upload"]["transient_retries"])
        self.partsize = int(cfg["upload"]["partsize_mb"]) * 1024 * 1024
        self._init_lock = asyncio.Lock()
        self._last_init = 0.0
        self._makedirs_lock = asyncio.Lock()
        self._cid_mem: dict[str, int] = {}
        # 目录内容缓存：{pid: (条目, 取回时间)}。上游实测「同一目录被反复列会触发 115 限流（405）」，
        # 洗版清理是「一个文件列一次目录」，整季下载会连打，所以加 TTL 复用。
        # 注意：TTL 只在读取时判断，过期条目不会自己消失 —— 每个条目是那个目录的
        # **完整文件列表**（几百个 dict）。媒体库有几百个目录时，长跑会把这些已过期的
        # 列表一直持在内存里，所以必须自己淘汰（见 list_dir 写入前）。
        self._dir_cache: dict[int, tuple[list, float]] = {}
        self._dir_cache_ttl = 30.0
        self._dir_cache_max = 64        # 最多缓存这么多个目录（dict 有序 = 近似 LRU）
        # 115 的 fs_delete 文档明确要求「不要并发执行」（删除与从回收站还原互斥），
        # 而 upload.concurrency 允许两个文件同时走到清理，所以删除必须串行化。
        self._delete_lock = asyncio.Lock()

    # ---------- 节流 + 瞬态重试 ----------

    async def _throttle(self) -> None:
        async with self._init_lock:
            wait = self._last_init + self.min_interval - time.monotonic()
            if wait > 0:
                await asyncio.sleep(wait)
            self._last_init = time.monotonic()

    async def _retry_transient(self, fn, what: str):
        for attempt in range(self.transient_retries + 1):
            await self._throttle()
            try:
                return await fn()
            except Exception as exc:  # noqa: BLE001
                # 硬限流 / 风控：短间隔原地连试只会把冷却拉得更长，立刻上抛，
                # 由 Uploader 的共享冷却接手（借鉴 MoviePilot 的全体接口冷却）。
                if is_rate_limited(exc):
                    raise
                if attempt < self.transient_retries and is_transient(exc):
                    backoff = 2.0 * (2 ** attempt) + random.uniform(0, 0.5)
                    logger.warning("%s 瞬态错误（第 %d 次重试，等待 %.1fs）：%s",
                                   what, attempt + 1, backoff, exc)
                    await asyncio.sleep(backoff)
                    continue
                raise

    # ---------- 目录 ----------

    async def ensure_pid(self, cloud_dir: str) -> int:
        path = normalize_cloud_path(cloud_dir)
        if path == "/":
            return 0
        if path in self._cid_mem:
            return self._cid_mem[path]
        cached = self.store.cid_get(path)
        if cached is not None:
            self._cid_mem[path] = cached
            return cached
        async with self._makedirs_lock:                     # 全局锁防并发重复建目录
            if path in self._cid_mem:
                return self._cid_mem[path]
            resp = await self.client.fs_makedirs(path, async_=True)
            # fs_makedirs 不自己检查业务错误：HTTP 200 + {"state": false, "errno": 99}
            # 会原样返回。不在这里转成异常，cookie 失效就只是一句「无法解析 cid」，
            # 断路器认不出来，3 次后整批文件被标成「错误」。
            _check_business(resp)
            cid = parse_dir_cid(resp)
            if cid is None:
                raise RuntimeError(f"fs_makedirs 无法解析 cid：{path} / {str(resp)[:200]}")
            cid = int(cid)
            self._cid_mem[path] = cid
            self.store.cid_set(path, cid)
            logger.info("目录就绪 %s (cid=%s)", path, cid)
            return cid

    async def cached_pid(self, cloud_dir: str) -> int | None:
        """**只从缓存**解析目录 cid，绝不调 `fs_makedirs`。拿不到就返回 None。

        巡检（`sweep_cloud_episode_duplicates`）专用。为什么不能直接用 `ensure_pid`：
        它命中不了缓存时会 `fs_makedirs(path)` —— 对云端**早已不存在**的目录
        （比如库里留着一条早已被删掉的 `target_dir`）会**凭空建出一整条空目录树**。
        巡检是只读核对，不该有这种副作用。
        拿不到 cid 意味着这目录从没被本程序传过东西（传过就会有缓存），跳过是对的。
        """
        path = normalize_cloud_path(cloud_dir)
        if path == "/":
            return 0
        mem = getattr(self, "_cid_mem", None)
        if isinstance(mem, dict) and path in mem:
            return int(mem[path])
        try:
            cached = self.store.cid_get(path)
        except Exception as exc:  # noqa: BLE001
            logger.warning("巡检：读 cid 缓存失败 %s：%s", path, exc)
            return None
        if cached is not None:
            if isinstance(mem, dict):
                mem[path] = int(cached)
            return int(cached)
        return None

    async def forget_pid(self, cloud_dir: str) -> None:
        """秒传报 10014（云端目录不存在）时清缓存，让下一次 ensure_pid 真正重建目录。

        内存和 SQLite **两份都要清**：ensure_pid 的顺序是「先看内存 → 再看库 →
        都没有才调 fs_makedirs」。只清内存的话，第二次进来立刻从库里读回同一个
        旧 cid，fs_makedirs 根本不会被调用 —— 那句「清缓存后重建目录」就成了空转，
        10014 会一轮一轮重复报下去，永远不会自愈。
        """
        path = normalize_cloud_path(cloud_dir)
        self._cid_mem.pop(path, None)
        try:
            self.store.cid_del(path)
        except AttributeError:          # 兼容没有 cid_del 的旧 store / 测试替身
            pass

    # ---------- 目录内容 / 删除（洗版清理用） ----------

    async def list_dir(self, pid: int, use_cache: bool = True) -> list[dict]:
        """列出目录里的**文件**条目（分页，跳过子目录）。

        实测（真 115）：文件条目带 `fid`（自身 id）+ `ico`（扩展名，如 "mkv"）+ `s`（字节数）；
        文件夹条目**没有** `fid`/`ico`，它的身份 id 在 `cid` 键上。
        所以判「是文件」只看 `fid` 在不在 —— 拿 `ico == "folder"` 当过滤条件是错的
        （那个键在文件夹条目上压根不存在，等于没过滤）。
        """
        key = int(pid)
        cache = getattr(self, "_dir_cache", None)
        if use_cache and isinstance(cache, dict):
            ttl = float(getattr(self, "_dir_cache_ttl", 30.0))
            hit = cache.get(key)
            if hit and time.monotonic() - hit[1] < ttl:
                return list(hit[0])
        out: list[dict] = []
        offset = 0
        page = 1150                                     # 115 单页上限
        seen_ids: set[str] = set()                      # 按 fid 去重（防服务端忽略 offset）
        prev_sig: tuple | None = None                   # 上一页的 fid 签名（检测「反复给同一批」）
        truncated = False
        while True:
            resp = await self.client.fs_files(
                {"cid": str(pid), "offset": offset, "limit": page,
                 "show_dir": 1, "cur": 1}, async_=True)
            data = (resp or {}).get("data")
            if isinstance(data, dict):
                rows = data.get("list") or []
                total = int(data.get("count") or (resp or {}).get("count") or len(rows))
            elif isinstance(data, list):
                rows = data
                total = int((resp or {}).get("count") or len(rows))
            else:
                rows = (resp or {}).get("list") or []
                total = int((resp or {}).get("count") or len(rows))
            if not rows:
                break                                   # 没有更多了

            # 服务端若忽略 offset、每页给同一批，翻页会永远转下去：用「本页 fid 签名
            # 与上一页相同」判定卡住，立刻停（这种情况代理/网关坏掉时会出现）。
            sig = tuple(str(r.get("fid")) for r in rows if isinstance(r, dict))
            if sig and sig == prev_sig:
                logger.warning("列目录 pid=%s 时服务端反复返回同一批（第 %d 条起），已停止翻页",
                               pid, offset)
                break
            prev_sig = sig

            for row in rows:
                if not isinstance(row, dict):
                    continue
                fid = row.get("fid")
                if fid in (None, ""):
                    continue                            # 文件夹条目（身份 id 在 cid 上）
                fid_s = str(fid)
                if fid_s in seen_ids:
                    continue                            # 去重：同一文件不重复入列
                seen_ids.add(fid_s)
                out.append(row)

            # 游标必须用**实际返回条数**推进，不能固定加 page：服务端有自己的单页上限时
            # （很常见），固定加 page 会把中间整段数据跳过。实测：2500 个文件、服务端每页
            # 只给 500 条时，请求序列 (0,1150)(1150,1150)(2300,1150) 只拿回 1200 条，**漏
            # 1300 条** —— 而 list_dir 正是洗版清理「找同集旧版」的依据，漏掉的旧版永远
            # 清不掉，且没有任何报错。
            offset += len(rows)
            if len(out) >= MAX_DIR_ITEMS:
                truncated = True
                break
            if offset >= total:
                break
        if truncated:
            # 截断必须可见：否则又是「静默少数据」。
            logger.warning("目录 pid=%s 条目超过 %d，本次只读了前 %d 条（旧版本可能因此漏清）",
                           pid, MAX_DIR_ITEMS, len(out))
        self._remember_dir(key, out)
        return out

    def _remember_dir(self, key: int, entries: list) -> None:
        """写入目录缓存，顺手淘汰：先清过期，再按插入顺序压到上限。

        TTL 只影响「能不能复用」，不会让条目消失；不主动淘汰的话，条目数只增不减
        （每个条目是该目录的完整文件列表），长跑就是一条稳定的内存增长曲线。
        属性一律 getattr 取值：测试里会手工构造 P115（走 __new__、不过 __init__），
        项目里对这类实例既有约定就是用 getattr 守卫。
        """
        cache = getattr(self, "_dir_cache", None)
        if not isinstance(cache, dict):
            return
        cap = max(1, int(getattr(self, "_dir_cache_max", 64)))
        ttl = float(getattr(self, "_dir_cache_ttl", 30.0))
        now = time.monotonic()
        if len(cache) >= cap:
            for k in [k for k, (_, ts) in cache.items() if now - ts >= ttl]:
                cache.pop(k, None)
            while len(cache) >= cap:
                cache.pop(next(iter(cache)), None)
        cache[key] = (list(entries), now)

    async def delete_file(self, file_id) -> bool:
        """把文件移进 115 回收站（`/rb/delete`，可恢复，非物理删除）。

        115 的接口文档明确要求「不要并发执行」（删除与从回收站还原互斥），
        而 upload.concurrency 允许两个文件同时走到清理，所以用实例锁串行化。
        """
        async with self._delete_lock:
            resp = await self.client.fs_delete({"fid": str(file_id)}, async_=True)
        return bool(isinstance(resp, dict) and resp.get("state"))

    async def cleanup_previous(self, pid: int, keep_name: str, keep_size: int,
                               max_delete: int, keep_fid: str = "",
                               keep_fids=None, keep_names=None) -> dict:
        """洗版清理：同一集只留最新版，其余同集**旧版本**移进回收站。

        三道「别动它」：标识命中（最可靠，见下）、文件名完全相同、大小完全相同。
        标识那道要注意：秒传落库的 file_id 实测是 **pickcode**（形如 abcd0demo0pick001），
        而目录条目里的 `fid` 是数字串 —— 所以必须同时比对 `fid` / `pc` / `file_id`。

        `keep_fids` / `keep_names` 是**额外**的保护集合（调用方传「同集其它仍在本地、
        且已上传成功」的版本）。没有它就会这样：同一集两个版本几乎同时传完，
        A 的清理把 B 当成旧版删掉、B 的清理把 A 删掉 ⇒ **云端同集一个不剩**，
        而本地两条都是「已上传」终态、strm 指向不存在的文件。本地已复现（串行与并发都会）。
        判据是「本地文件是否还在」：洗版时旧版的本地文件已被换掉/删除 ⇒ 不保护 ⇒ 照旧清理；
        同集两个都还在本地 ⇒ 都是正当新版本 ⇒ 都保护。

        返回 {"deleted": [文件名…], "note": 说明}；认不出季集 / 没有旧版本 / 多于上限都只回说明。
        """
        key = episode_key(keep_name)
        if key is None:
            return {"deleted": [], "note": "认不出季集（文件名里没有 SxxExx），跳过"}
        keep_ids: set[str] = set()
        for cand in [keep_fid, *(keep_fids or ())]:
            text = str(cand or "").strip()
            if text and text not in ("0", "None"):
                keep_ids.add(text)
        explicit_names: set[str] = {str(n) for n in (keep_names or ()) if n}
        auto_name = str(keep_name) if keep_name else ""
        rows = await self.list_dir(pid)

        def _marks(row: dict) -> set[str]:
            return {str(row.get(k)) for k in ("fid", "pc", "file_id")
                    if row.get(k) not in (None, "")}

        # 「刚上传那条」是否已被**标识**精确锁定？锁定了的话，自动加入的 keep_name
        # 必须让位给标识判定。
        #
        # 不让位的后果（实测）：把 keep_name 自动塞进保护集后
        #   `if name in keep_names_set: continue`
        # 会把**所有与 keep_name 同名的条目**一并保护住。而
        #   ① 云端同集同名重复（用户实际遇到：两条逐字同名的 S01E33）
        #   ② 115 同名自动改名（新版成 "xxx (1).mkv"，**旧的那条名字正好等于 keep_name**）
        # 这两种情形下旧条目名恰好就是 keep_name ⇒ 永远跳过 ⇒ 洗版清理静默失效：
        # 面板开关是开着的、日志里连一行都没有。
        #
        # 注意区分两类保护：
        #   - `keep_name`（自动）：只是「无标识时的兜底」，有标识时让位；
        #   - `explicit_names`（调用方显式传的同集其它正当版本）：**始终**保护，
        #     因为那确实是另一条要留下的文件，不能因为同名就连它一起删。
        hit_by_id = bool(keep_ids) and any(_marks(r) & keep_ids for r in rows)
        same_name_others = [r for r in rows
                            if auto_name and str(r.get("n") or r.get("name") or "") == auto_name
                            and not (_marks(r) & keep_ids)] if auto_name else []

        victims: list[tuple[str, str]] = []
        same_episode_all = [r for r in rows
                            if episode_key(str(r.get("n") or r.get("name") or "")) == key]
        for row in rows:
            name = str(row.get("n") or row.get("name") or "")
            fid = row.get("fid") or row.get("file_id")
            if not name or fid in (None, ""):
                continue                                 # list_dir 已滤掉目录，这里再兜一层
            if keep_ids and _marks(row) & keep_ids:
                continue                                 # 刚上传那条 / 同集正当版本（按标识，最可靠）
            if name in explicit_names:
                continue                                 # 调用方显式保护的正当版本，始终让位
            # 标识已把「刚上传那条」唯一确定 ⇒ 本条同名条目是重复项/旧版，
            # 不再走名字与大小两道闸门（否则同名旧版永远清不掉）。
            locked = bool(hit_by_id and auto_name and name == auto_name)
            if not locked and auto_name and name == auto_name:
                continue                                 # 无标识时的兜底：别动同名条目
            if episode_key(name) != key:
                continue
            try:
                size = int(row.get("s") or row.get("size") or 0)
            except (TypeError, ValueError):
                size = 0
            if not locked and keep_size and size == keep_size:
                continue                                 # 大小一模一样：更像刚传那条被改过名，别动
            victims.append((name, str(fid)))
        if not victims:
            # 云端同名多条却没动手：必须**可见**（原来只说「没有旧版本」，
            # 看日志会以为没事，其实是有重复清不掉）。
            if same_name_others:
                why = ("这次没有可用的文件标识（file_id/pickcode），分不清哪条是新的"
                       if not keep_ids else "同名条目在保护名单里")
                return {"deleted": [],
                        "note": (f"云端同集有 {len(same_name_others)} 条与本次上传同名的条目，"
                                 f"{why}，本次不动手")}
            # 同集实际有多条、但一条都没被判成旧版 —— 也要说出来。
            # 用户真机报障的场景正是这一类：云端 `HDR` 与无 `HDR` 两条同集文件都在，
            # 调用方把另一条当成「同批正当版本」保护起来 ⇒ 一条都不删。
            # 原来这里返回静默的「没有旧版本」，而调用方又刻意不打印这个 note
            # ⇒ 界面上开关开着、日志里连一行都没有，「说生效、实际没生效」。
            if len(same_episode_all) > 1:
                kept = [str(r.get("n") or r.get("name") or "") for r in same_episode_all]
                return {"deleted": [],
                        "note": (f"云端同集共 {len(same_episode_all)} 条，"
                                 f"全部判为正当版本（同批保护或本次上传那条），本次不动手："
                                 + "、".join(kept[:5]))}
            return {"deleted": [], "note": "没有旧版本"}
        if max_delete > 0 and len(victims) > max_delete:
            return {"deleted": [],
                    "note": f"同集旧版本 {len(victims)} 个，超过上限 {max_delete}，本次不动手"}
        done: list[str] = []
        for name, fid in victims:
            try:
                if await self.delete_file(fid):
                    done.append(name)
                    logger.info("洗版清理：已移入回收站 %s", name)
                else:
                    logger.warning("洗版清理：删除失败 %s", name)
            except Exception as exc:  # noqa: BLE001
                logger.warning("洗版清理：删除出错 %s：%s", name, exc)
        if done:
            cache = getattr(self, "_dir_cache", None)    # 目录内容变了，缓存作废
            if isinstance(cache, dict):
                cache.pop(int(pid), None)
        return {"deleted": done, "note": f"清掉 {len(done)} 个同集旧版本"}

    # ---------- 同集清理（**纯云端时间**判据） ----------
    # 用户明确的要求（原话）：「你只能在 115 云端去核对，本地肯定是没有的，因为本地的文件
    # 在秒传完已经被删掉了」。实测生产正是 `delete_after_upload=True`：每个上传成功的版本
    # 本地文件都被收尾删掉、库里 `source_deleted=1` ⇒ 任何「本地文件在不在」的判据都会把
    # 同集**所有**版本当成正当版本保护起来，清理永久空转（实测 2 小时内 `清理|洗版|旧版`
    # 零行，云端 E33 一直是 18:11 与 19:15 两条）。
    # 所以判据只用 115 条目自身的时间字段。
    _CLOUD_TS_KEYS = ("te", "tp", "tu", "pt", "uppt", "user_ptime", "ptime",
                      "user_utime", "utime", "mtime", "up_time", "t")

    @classmethod
    def cloud_ts(cls, row: dict) -> float:
        """取云端条目的时间戳（越大越新）。取不到返回 0。

        实测（真 115）文件条目带：
          `te` / `tp` / `tu` = epoch 秒（如 `1789989329` = 2026-09-21 19:15:29 +0800）
          `t`  = `"YYYY-MM-DD HH:MM"`（本地时区，只到分钟）
        所以优先 `te`（秒级最精确），字符串日期作兜底。
        """
        for k in cls._CLOUD_TS_KEYS:
            v = row.get(k)
            if v in (None, ""):
                continue
            try:
                n = float(v)
            except (TypeError, ValueError):
                s = str(v).strip()
                try:
                    fmt = "%Y-%m-%d %H:%M:%S" if s.count(":") == 2 else "%Y-%m-%d %H:%M"
                    return datetime.datetime.strptime(s, fmt).timestamp()
                except Exception:  # noqa: BLE001
                    continue
            if n > 0:
                return n
        return 0.0

    @classmethod
    def rank_same_episode(cls, rows: list[dict], local_lookup=None) -> dict:
        """给同一集的多条云端条目排「新旧」，返回 {"ranks": [...], "basis": …} 或 {"note": …}。

        「最新」= **后下载的那一份**，所以优先按本地下载时间：`local_lookup(row)` 返回
        `(本地 mtime, 首次入库时间)`（由 Uploader 用状态库里的记录对上云端条目），
        **每一条都对得上**且最新那条唯一时采用。——云端上传时间会骗人：新版本还在排队、
        老版本的秒传先命中，或者老版本被重新排队，都会让「后秒传上去」的反而是旧的。
        只要有一条对不上（别的工具传的、库里没有）/ 时间并列，就退回 115 条目自带的
        上传时间（原先的判据）；再拿不到就保守不动手。
        时间仍然并列时，PROPER / REPACK / v2 这类修订标记算更新的那份。
        """
        def _name(row: dict) -> str:
            return str(row.get("n") or row.get("name") or "")

        def _ver(row: dict) -> int:
            return version_score(_name(row))

        if local_lookup:
            locs = [local_lookup(r) for r in rows]
            if all(x is not None for x in locs):
                # local_lookup 仍返回 (mtime, created_at)；这里把修订标记插在中间，
                # 后下载的照旧赢，只有时间并列才比 v2/PROPER/REPACK。
                ranks = []
                for loc, row in zip(locs, rows, strict=True):
                    try:
                        mt, created = float(loc[0]), float(loc[1] if len(loc) > 1 else 0.0)
                    except (TypeError, ValueError, IndexError):
                        mt, created = 0.0, 0.0
                    ranks.append((mt, _ver(row), created))
                top = max(ranks)
                if ranks.count(top) == 1:
                    i = ranks.index(top)
                    mt_top = ranks[i][0]
                    if sum(1 for r in ranks if r[0] == mt_top) == 1:
                        basis = "本地下载时间"
                    elif sum(1 for r in ranks if r[0] == mt_top and r[1] == ranks[i][1]) == 1 and ranks[i][1]:
                        basis = "版本标记（PROPER/REPACK/v2）"
                    else:
                        basis = "本地下载时间"
                    return {"ranks": ranks, "basis": basis}
        ts = [cls.cloud_ts(r) for r in rows]
        newest = max(ts) if ts else 0
        if newest <= 0:
            return {"note": (f"云端同集 {len(rows)} 条，但条目没有可用时间字段，"
                             f"分不清哪条是后传的，本次不动手")}
        ranks = [(t, _ver(r)) for t, r in zip(ts, rows, strict=True)]
        top = max(ranks)
        if ranks.count(top) != 1:
            return {"note": (f"云端同集 {len(rows)} 条，最新那条的时间不唯一"
                             f"（{ts.count(newest)} 条并列），本次不动手")}
        if ts.count(newest) == 1:
            return {"ranks": ranks, "basis": "云端上传时间"}
        return {"ranks": ranks, "basis": "版本标记（PROPER/REPACK/v2）"}

    async def cleanup_episode_newest(self, pid: int, keep_name: str,
                                     max_delete: int = 0, keep_fid: str = "",
                                     local_lookup=None, dry_run: bool = False) -> dict:
        """同集只留**最新**的那条，其余移入 115 回收站（可恢复）。

        同一集 = 同一个云端文件夹里 **季集号相同**（扩展名、画质标签、字幕组都不参与；
        剧名按 `upload.cleanup_title_match` 比，见 episode.py）。
        谁最新见 `rank_same_episode`（本地下载时间优先，云端上传时间兜底）。
        安全护栏：
          - 时间并列 / 全部取不到 ⇒ **保守不动手**，并返回可见 note（不静默）；
          - 靠云端上传时间裁决时，`keep_fid` 命中「本次刚上传那条」且它**不是**最新
            （同集另有更晚的版本，或用户点的是老版本的「重新排队」）⇒ **让位不动手**；
            靠本地下载时间裁决时不让位（本地时间才是「谁后下载」的权威）；
          - 永远不删「最新那条」，所以新版本还没秒传成功时，云端旧版不会被删光
            （清理只在云端已有 ≥2 条同集时才会动手）；
          - `dry_run=True`：只记日志和返回 `would_delete`，不删。
        返回 {"deleted": [...], "note": …, "kept": 保留的文件名, "basis": 判据, "would_delete": [...]}。
        """
        keep_ep = parse_episode(keep_name)
        if keep_ep is None:
            return {"deleted": [], "note": "认不出季集（文件名里没有 SxxExx / 第N集 等），跳过"}
        # `use_cache=False`：必须拿**新鲜**的目录内容（缓存 30 秒，刚传完的那条可能还不在里面）。
        rows = await self.list_dir(pid, use_cache=False)
        same: list[dict] = []
        title_clash: list[str] = []
        for r in rows:
            nm = str(r.get("n") or r.get("name") or "")
            e = parse_episode(nm)
            if e is None or e.key != keep_ep.key:
                continue
            if titles_compatible(keep_ep, e):
                same.append(r)
            else:
                title_clash.append(nm)
        if len(same) < 2:
            if title_clash and not same:
                return {"deleted": [],
                        "note": (f"云端有同集（{keep_ep.key}）但剧名与本次上传的不兼容"
                                 f"（{title_clash[0]}），按不同剧处理、本次不动手；"
                                 f"确认是同一部剧的话把 upload.cleanup_title_match 设为 ignore")}
            return {"deleted": [], "note": "没有旧版本"}
        rk = P115.rank_same_episode(same, local_lookup)
        if "ranks" not in rk:
            return {"deleted": [], "note": rk["note"]}
        ranks, basis = rk["ranks"], rk["basis"]
        top = max(ranks)
        keeper = same[ranks.index(top)]
        keeper_name = str(keeper.get("n") or keeper.get("name") or "")
        mark = str(keep_fid or "").strip()
        if mark and basis != "本地下载时间":
            # 只有靠云端上传时间裁决时才让位：本地下载时间是权威的「谁后下载」，
            # 老版本即使是刚秒传上去的，也该被替换掉
            mine = [rk_ for rk_, r in zip(ranks, same, strict=True)
                    if mark in (str(r.get("pc") or ""), str(r.get("fid") or ""))]
            if mine and max(mine) < top:
                return {"deleted": [],
                        "note": ("本次上传那条不是最新的（同集另有更新的版本），"
                                 "交给它处理，本次不动手")}
        victims = [(str(r.get("n") or r.get("name") or ""),
                    str(r.get("fid") or r.get("file_id") or ""))
                   for rk_, r in zip(ranks, same, strict=True) if rk_ < top]
        if not victims:
            return {"deleted": [], "note": "没有旧版本"}
        if max_delete > 0 and len(victims) > max_delete:
            return {"deleted": [],
                    "note": f"同集旧版本 {len(victims)} 个，超过上限 {max_delete}，本次不动手"}
        if dry_run:
            names = [n for n, _ in victims]
            logger.info("洗版【仅记录，未删除】：%s 是最新（%s），本该移入回收站：%s",
                        keeper_name, basis, "、".join(names))
            return {"deleted": [], "would_delete": names, "kept": keeper_name, "basis": basis,
                    "note": f"仅记录模式：本该清掉 {len(names)} 个同集旧版本"}
        done: list[str] = []
        for name, fid in victims:
            if not fid:
                continue
            try:
                if await self.delete_file(fid):
                    done.append(name)
                    logger.info("洗版替换：保留 %s，已把旧版 %s 移入 115 回收站（判据：%s）",
                                keeper_name, name, basis)
                else:
                    logger.warning("同集清理：删除失败 %s", name)
            except Exception as exc:  # noqa: BLE001
                logger.warning("同集清理：删除出错 %s：%s", name, exc)
        if done:
            cache = getattr(self, "_dir_cache", None)
            if isinstance(cache, dict):
                cache.pop(int(pid), None)
        return {"deleted": done, "kept": keeper_name, "basis": basis,
                "note": f"清掉 {len(done)} 个同集旧版本"}

    # ---------- 秒传 ----------

    async def _upload_init(self, file_path: str, size: int, sha1: str, pid: int, what: str) -> dict:
        """上传初始化：秒传和分块上传共用（同一个接口，返回里说明命中还是要真传）。"""
        fname = os.path.basename(file_path)

        async def read_range(range_spec: str) -> bytes:
            spec = range_spec.strip().removeprefix("bytes=")
            start_s, _, end_s = spec.partition("-")
            start = int(start_s or 0)
            end = int(end_s) if end_s else None
            with open(file_path, "rb") as f:
                f.seek(start)
                return f.read() if end is None else f.read(end - start + 1)

        async def call():
            return await self.client.upload_file_init(
                filename=fname, filesize=size, filesha1=sha1,
                read_range_bytes_or_hash=read_range, pid=pid, async_=True,
                parse=_parse_upload_init,
            )

        resp = await self._retry_transient(call, f"{what} {fname}")
        # check_response 通常会把限流变成异常；万一返回了 state:false 的正文，
        # 也要认出来，不能落到下面被当成「秒传未命中」。
        if is_rate_limited(resp):
            raise RateLimitedError(_blob(resp) or "115 限流或风控", resp)
        return resp

    async def rapid(self, file_path: str, size: int, sha1: str, pid: int) -> tuple[bool, dict]:
        resp = await self._upload_init(file_path, size, sha1, pid, "秒传初始化")
        data = resp.get("data") or {}
        hit = resp.get("reuse") is True and resp.get("state") is True
        info = {
            "status": resp.get("status"),
            "file_id": str(data.get("file_id") or data.get("id") or data.get("pickcode")
                           or resp.get("pickcode") or ""),
        }
        if not hit:
            info["reason"] = (resp.get("message") or resp.get("error") or resp.get("msg")
                              or f"status={resp.get('status')}")
        return hit, info

    # ---------- 分块上传（断点续传） ----------

    async def multipart(self, file_path: str, pid: int, sha1: str, record: dict) -> dict:
        from p115client.tool import P115MultipartUpload
        from p115oss import oss_multipart_upload_init, oss_multipart_upload_part_iter
        from p115oss.oss import oss_url

        endpoint = oss_endpoint(getattr(self, "cfg", None) or {})
        # 发给阿里云的请求只靠 OSS 临时令牌签名，不带 115 cookie（那是另一家的服务器，
        # 而且 client.cookies 是 CookieJar，当请求头用本来就不对）。

        up, parts = None, []
        if record.get("upload_id") and record.get("upload_oss_url") and record.get("upload_callback"):
            try:
                up = P115MultipartUpload(record["upload_oss_url"], file_path,
                                         json.loads(record["upload_callback"]), record["upload_id"])
                parts = list(await up.list_parts(async_=True) or [])
                logger.info("断点续传：%s 已有 %d 个分块", os.path.basename(file_path), len(parts))
            except Exception as exc:  # noqa: BLE001
                # 暂时读不到分块不等于断点失效；交给调度器退避，不能重传已完成的块。
                if (is_auth_error(exc) or is_rate_limited(exc)
                        or is_soft_busy(exc) or is_part_retryable(exc)):
                    raise
                logger.warning("断点失效（%s），从头开始：%s", os.path.basename(file_path), exc)
                up, parts = None, []

        if up is None:
            # 用和秒传同一个账号接口。原来调 p115oss.upload_file_init 却没传 user_id/user_key，
            # 它会改走要 authorization 头的开放接口，普通上传必然失败。
            resp = await self._upload_init(file_path, os.path.getsize(file_path), sha1, pid,
                                           "上传初始化")
            if resp.get("reuse") is True and resp.get("state") is True:
                # 等待期间别人传了同样的文件：初始化直接命中，没有分块可传。
                logger.info("上传初始化时已秒传命中：%s", os.path.basename(file_path))
                return {"state": True, "reuse": True, "file_id": upload_mark(resp)}
            data = resp.get("data") or resp
            callback = data.get("callback")
            if not (data.get("object") and data.get("bucket") and callback):
                reason = (resp.get("message") or resp.get("error") or resp.get("msg")
                          or resp.get("statusmsg") or f"status={resp.get('status')}")
                raise RuntimeError(f"115 没有给出上传地址：{reason}")
            url = oss_url(data["object"], bucket=data["bucket"], endpoint=endpoint)
            upload_id = await oss_multipart_upload_init(url, async_=True)
            up = P115MultipartUpload(url, file_path, callback, upload_id)
            fresh_size = part_size_for(os.path.getsize(file_path), self.partsize)
            self.store.set(record["path"], upload_id=upload_id, upload_oss_url=url,
                           upload_callback=json.dumps(callback), upload_partsize=fresh_size)
            parts = []

        # 续传必须用**建断点时**的分块大小：两次运行之间用户改了 partsize_mb，
        # 按新值切块会让已传分块与本地偏移对不上。
        file_size = os.path.getsize(file_path)
        partsize = part_size_for(file_size, self.partsize)
        if parts:
            partsize = int(record.get("upload_partsize") or 0) or partsize
        done, skip = resume_prefix(parts, partsize, file_size)
        if parts and len(done) != len(parts):
            logger.warning("断点续传：%s 云端 %d 个分块里只有前 %d 个连续可用，其余重传",
                           os.path.basename(file_path), len(parts), len(done))
        total = max(file_size, 1)
        sent = skip
        progress = ProgressThrottle(lambda pct: self.store.set(record["path"], progress=pct))
        progress.update(sent / total * 100, force=bool(skip))

        def reporthook(delta: int):
            # p115oss 每读 64KB 回调一次：10GB ≈ 16 万次。只在内存里累加，
            # 由 ProgressThrottle 按时间/百分比节流后才写库。
            nonlocal sent
            sent += int(delta or 0)
            progress.update(sent / total * 100)

        with open(file_path, "rb") as fh:
            failures = 0
            while True:
                # 【第 48 处】p115oss 的 part_iter 不会自己跳过已传数据（其文档原话：
                # 「如果需要跳过一定的数据，请提前处理好」）。原来句柄停在偏移 0、分块编号却
                # 从 len(parts)+1 开始 ⇒ 第 N+1 块传的是文件开头的数据，云端拼出来是坏文件。
                # 原地重试时同理：偏移 = 已完成分块的字节数，编号 = 已完成个数 + 1。
                offset = sum(_part_field(p, "Size", "size") for p in done)
                fh.seek(offset)
                sent = offset
                try:
                    async for part in oss_multipart_upload_part_iter(
                        up.url, up.upload_id, fh,
                        part_number_start=len(done) + 1, partsize=partsize,
                        endpoint=endpoint, reporthook=reporthook, async_=True,
                    ):
                        done.append(part)
                        failures = 0               # 只要还在往前走，就不累计失败次数
                    break
                except Exception as exc:  # noqa: BLE001
                    if failures >= PART_RETRIES or not is_part_retryable(exc):
                        raise
                    failures += 1
                    wait = PART_RETRY_DELAY * (2 ** (failures - 1))
                    logger.warning("分块 %d 上传失败（第 %d/%d 次原地重试，%.1fs 后，已完成 %d 块）：%s",
                                   len(done) + 1, failures, PART_RETRIES, wait, len(done), exc)
                    progress.update(sum(_part_field(p, "Size", "size") for p in done) / total * 100,
                                    force=True)       # 进度退回到已完成分块的位置
                    await asyncio.sleep(wait)
        progress.update(sent / total * 100, force=True)

        result = await up.complete(done, async_=True)
        # 数据到了阿里云不等于进了网盘：要等 OSS 回调 115、115 应答成功才算。回调失败时
        # OSS 返回的是 XML（203 CallbackFailed）或 state:false。当成功处理的话，
        # 开了「传完删本地」就会把网盘里并不存在的文件从本地删掉。
        if isinstance(result, (str, bytes)):     # 应答没标 application/json 时，库会原样给文本
            try:
                result = json.loads(result)
            except ValueError:
                pass
        if not isinstance(result, dict):
            raise RuntimeError(f"分块已传完，但 115 没有确认入库：{str(result)[:200]}")
        _check_business(result)
        # OSS 完成后的 115 回调响应里带的是 pick_code/pickcode、没有 file_id ——
        # 不补这一手，分块路径落库的标识就是空的，「别删刚上传那条」那道护栏会缺一角
        if not result.get("file_id"):
            mark = upload_mark(result)
            if mark:
                result["file_id"] = mark
        return result


class StubP115:
    """--dry-run：不联网，模拟 115 行为，用于验证扫描/状态机/目录映射。"""

    def __init__(self, cfg: dict, store, fail_first: int = 2):
        self.cfg = cfg
        self.store = store
        self.partsize = int(cfg["upload"]["partsize_mb"]) * 1024 * 1024
        self.fail_first = fail_first
        self._cid = 700
        self._mem: dict[str, int] = {}
        self._rapid_calls: dict[str, int] = {}

    async def ensure_pid(self, cloud_dir: str) -> int:
        path = normalize_cloud_path(cloud_dir)
        if path not in self._mem:
            self._cid += 1
            self._mem[path] = self._cid
            logger.info("[dry-run] fs_makedirs(%s) → cid=%s", path, self._cid)
        return self._mem[path]

    async def forget_pid(self, cloud_dir: str) -> None:
        return None

    # ---------- 洗版清理（dry-run 只打日志，不真删任何东西） ----------

    async def list_dir(self, pid: int, use_cache: bool = True) -> list[dict]:
        """dry-run 的「云端内容」：把已上传、且目标目录是本 pid 的记录还原成条目。

        `use_cache` 只为与真实 `P115.list_dir` 签名一致（dry-run 没有缓存，
        忽略该参数）—— 调用方现在会传 `use_cache=False` 要求新鲜数据。
        """
        cloud = next((p for p, c in self._mem.items() if int(c) == int(pid)), None)
        if cloud is None:
            return []
        rows, _ = self.store.list_tasks(limit=1000)
        return [{"n": os.path.basename(r["path"]), "s": r["size"],
                 "fid": f"stub-{r['path']}", "ico": ""}
                for r in rows
                if r["target_dir"] == cloud and r["status"] == "已上传"]

    async def delete_file(self, file_id) -> bool:
        logger.info("[dry-run] fs_delete(%s) → 移入 115 回收站", file_id)
        return True

    # 判断逻辑与真实客户端共用（只依赖 list_dir / delete_file）
    cleanup_previous = P115.cleanup_previous
    # 纯云端时间判据同样共用（stub 条目无 te/tp/tu/t ⇒ cloud_ts 返回 0 ⇒ 自然「保守不动手」，
    # 所以 dry-run 仍然安全）。不 alias 的话会走 Uploader 的 except AttributeError 回退老路径，
    # 于是 dry-run 验证的还是老判据 —— 补上这行让两边判据一致。
    cleanup_episode_newest = P115.cleanup_episode_newest

    async def rapid(self, file_path: str, size: int, sha1: str, pid: int) -> tuple[bool, dict]:
        n = self._rapid_calls.get(file_path, 0) + 1
        self._rapid_calls[file_path] = n
        await asyncio.sleep(0)
        if n > self.fail_first:
            logger.info("[dry-run] 秒传命中 %s（pid=%s，仅发过 %d 次校验请求）",
                        os.path.basename(file_path), pid, n)
            return True, {"status": 2, "file_id": f"stub{n}"}
        logger.debug("[dry-run] 秒传未命中 %s（第 %d 次，未上传任何数据）",   # 同真实客户端：逐条未命中不进 INFO
                    os.path.basename(file_path), n)
        return False, {"status": 1, "reason": "dry-run 模拟未命中"}

    async def multipart(self, file_path: str, pid: int, sha1: str, record: dict) -> dict:
        size = os.path.getsize(file_path)
        ps = part_size_for(size, self.partsize)
        blocks = max(1, (size + ps - 1) // ps)
        logger.info("[dry-run] 分块上传 %s：%d 块 × %dMB → pid=%s",
                    os.path.basename(file_path), blocks, ps // 1024 // 1024, pid)
        for i in range(blocks):
            self.store.set(record["path"], progress=round((i + 1) / blocks * 100, 2))
            await asyncio.sleep(0)
        return {"state": True, "file_id": f"stub-upload-{blocks}"}
