"""普通上传、通知、扫码登录的比对：两版各跑一遍，比较请求、传到云端的内容和库里的结果。约 30 秒。

    cd rust && cargo build --examples && python tests/parity_transfer.py

不联网：115、阿里云 OSS 和收通知的程序都是本机的假服务器。发给 OSS 的每个请求都用真正的
p115oss 重算一遍签名。需要 requirements.txt 里的全部依赖。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import re
import subprocess
import sys
import tempfile
import time
import urllib.parse
import zlib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import yaml
from parity import APP, Run
from parity_upload import COOKIE, PY_DRIVER, Fake115, fail, ok, read_rows, serve

import store as storemod
from p115oss.oss import oss_sign

KNOWN_DIFFERENCES = """
- 上传中断：Python 三次异常就标成「错误」；Rust 只要这次传成了至少一块就接着传、不计数，
  一块都没传成才计数。还没开始传就连不上的，只推迟、不计数。
- 传一块时连接断开：Rust 原地重传这一块。Python 的 HTTP 库会自己重发，但数据已经读完，发出去的是空的，
  靠 MD5 对不上才发现，然后整个文件等 30 秒再续传。
- 取上传令牌失败：Python 会一直原地重试，不停地请求；Rust 当成一次失败，过一阵再来。
- 令牌剩不到 5 分钟就换新的；Python 按本机时区比较，时区是 UTC 时会用到已经过期的。
- 断点里一块都没传成、之后又改过分块大小：Rust 按断点里存的切，Python 按新设置切。
- 上传期间文件被换掉：Rust 不管这次传没传成，都马上按新内容重新排队；Python 传失败时先按失败处理。
- 秒传没命中、正要普通上传时改成「仅秒传」：Rust 不再上传；Python 这个文件还是会传。
- 通知时连不上对方（连接超时）：Rust 算失败、会重试；Python 当成「对方未及时回执」算成功。
- 通知结果只补在「已上传」的记录后面；Python 不管记录这时是不是已经换了新内容。
- 扫码登录写 cookie：配置写成一行（p115: {cookie: …}）时 Rust 照样写得对，Python 会写坏配置文件。
"""
MIB = 1024 * 1024


class FakeCloud(Fake115):
    """在假 115 上加一个假的阿里云 OSS，还有收通知的地址。"""

    def __init__(self, reply, oss=None, notify=None):
        super().__init__(reply)
        self.oss, self.notify = oss or (lambda *a: None), notify or (lambda name: (200, b"ok"))
        self.uploads: dict[str, dict[int, bytes]] = {}      # 上传编号 → 已收到的分块
        self.calls: dict[str, list] = {}                    # 对象名 → 请求
        self.objects: dict[str, str] = {}                   # 传完的对象 → 内容的 SHA1
        self.notes: list = []

    def handle(self, h, body: bytes):
        host, url = h.headers.get("X-Orig-Host"), urllib.parse.urlsplit(h.path)
        if url.path.startswith("/api/v1/webhook/"):
            note = json.loads(body)
            self.notes.append((h.path, h.headers["Content-Type"], h.headers["User-Agent"], h.headers["Authorization"],
                               {**note, "event_time": abs(int(note["event_time"]) - time.time()) < 5,
                                "send_time": abs(int(note["send_time"]) - time.time()) < 5}))
            return self.notify(note["data"][0]["source_file"].rsplit("/", 1)[-1])
        if url.path == "/3.0/gettoken.php":
            if h.headers.get("cookie"):
                self.problems.append("取令牌时带了 cookie")
            return self.oss("令牌", ("GET", ""), 1) or (200, json.dumps(TOKEN).encode())
        if not host or not host.endswith("aliyuncs.com"):
            return super().handle(h, body)

        q = dict(urllib.parse.parse_qsl(url.query))
        key, headers = url.path.removeprefix("/"), {k.lower(): v for k, v in h.headers.items()}
        self.verify(h.command, f"https://{host}{h.path}", headers)
        calls = self.calls.setdefault(key, [])
        step = (h.command, "uploads" if "uploads" in q else q.get("partNumber") or "")
        calls.append((*step, host, tuple(sorted(q.items())), len(body),
                      headers.get("x-oss-callback"), headers.get("x-oss-callback-var")))
        special = self.oss(key, step, sum(c[:2] == step for c in calls))
        if special:
            return special if special != "断开" else None
        if step == ("POST", "uploads"):
            uid = f"UP{len(calls)}{zlib.crc32(key.encode()):08X}"
            self.uploads[uid] = {}
            return 200, f"<InitiateMultipartUploadResult><UploadId>{uid}</UploadId></InitiateMultipartUploadResult>".encode()
        parts = self.uploads.get(q["uploadId"])
        if parts is None:
            return 404, b"<Error><Code>NoSuchUpload</Code></Error>"
        if h.command == "PUT":
            parts[int(q["partNumber"])] = body
            return 200, b"", {"ETag": etag(body), "x-oss-hash-crc64ecma": "1"}
        if h.command == "GET":
            rows = [(n, b) for n, b in sorted(parts.items()) if n > int(q["part-number-marker"])]
            page = rows[:PAGE]
            more = "true" if len(rows) > PAGE else "false"
            last = page[-1][0] if page else 0
            xml = "".join(f"<Part><PartNumber>{n}</PartNumber><LastModified>x</LastModified>"
                          f"<ETag>{etag(b).replace(chr(34), '&quot;')}</ETag><Size>{len(b)}</Size></Part>" for n, b in page)
            return 200, (f"<ListPartsResult><NextPartNumberMarker>{last}</NextPartNumberMarker>"
                         f"<IsTruncated>{more}</IsTruncated>{xml}</ListPartsResult>").encode()
        listed = re.findall(rb"<Part><PartNumber>(\d+)</PartNumber><ETag>(.*?)</ETag></Part>", body)
        if [(int(n), e.decode()) for n, e in listed] != [(n, etag(parts[n])) for n in range(1, len(listed) + 1)]:
            self.problems.append(f"{key}：合并时的分块清单不对 {listed}")
        self.objects[key] = hashlib.sha1(b"".join(parts[int(n)] for n, _ in listed)).hexdigest()
        del self.uploads[q["uploadId"]]
        return 200, json.dumps({"state": True, "data": {"pick_code": f"pk{key}"}}).encode()

    def verify(self, method: str, url: str, headers: dict) -> None:
        """按收到的请求头，用 p115oss 重算签名。"""
        sent = {k: v for k, v in headers.items() if k in ("date", "content-type") or k.startswith("x-oss-")}
        if oss_sign(TOKEN, method, url, sent)["authorization"] != headers.get("authorization"):
            self.problems.append(f"{method} {url}：签名不对")
        if headers.get("cookie"):
            self.problems.append(f"{method} {url}：115 的 cookie 发给了阿里云")


PAGE = 2                # 分块列表一页给几条
TOKEN = {"StatusCode": "200", "AccessKeyId": "STS.id", "AccessKeySecret": "secret/+", "SecurityToken": "tok+/=",
         "Expiration": "2999-01-01T00:00:00Z"}
CALLBACK = {"callback": '{"callbackUrl":"http://x/中文","callbackBody":"a=${object}"}', "callback_var": '{"x:pick_code":"p"}'}


def etag(data: bytes) -> str:
    return f'"{hashlib.md5(data).hexdigest().upper()}"'


def key_of(name: str) -> str:
    return f"{zlib.crc32(name.encode()):08x}"


def go_upload(name: str) -> tuple:
    return ok(status=1, statuscode=0, pickcode="pc", bucket="bkt", object=key_of(name), callback=CALLBACK)


def content(name: str, size: int) -> bytes:
    return random.Random(name).randbytes(size)


# 文件名 → 大小。分块 1 MB，2 MB 以下算小文件
FILES = {"小.mkv": 3000, "大.mkv": 2 * MIB + 777, "正好两块.mkv": 2 * MIB, "命中.mkv": 10, "初始化时命中.mkv": 5000,
         "忙一次.mkv": 2 * MIB + 5, "没确认.mkv": 100, "被拒绝.mkv": 100, "没地址.mkv": 100, "超过上限.mkv": 4 * MIB + 1,
         "通知失败.mkv": 70, "通知没回.mkv": 80}


def reply_mixed(name: str, n: int, form: dict):
    if name in ("命中.mkv", "通知没回.mkv") or name == "初始化时命中.mkv" and n == 2:
        return ok(status=2, pickcode=f"pc{len(name)}")
    if name == "没地址.mkv":
        return ok(status=1, statusmsg="上传受限")
    return go_upload(name)


def oss_mixed(key: str, step: tuple, n: int):
    if key == key_of("忙一次.mkv") and step == ("PUT", "2") and n == 1:
        return 503, b"<Error><Code>ServiceUnavailable</Code></Error>"
    if key == key_of("没确认.mkv") and step == ("POST", ""):
        return 203, b"<Error><Code>CallbackFailed</Code></Error>"
    if key == key_of("被拒绝.mkv") and step == ("POST", ""):
        return 200, json.dumps({"state": False, "message": "空间不足", "code": 10002}).encode()
    return None


def notify_mixed(name: str):
    if name == "通知失败.mkv":
        return 500, "坏了".encode()
    if name == "通知没回.mkv":
        time.sleep(2.5)
    return 200, b"ok"


SMALL = "{mode: rapid_then_upload, small_file_mb: 2, partsize_mb: 1, max_file_gb: 0.00390625, delete_after_upload: true}"
RESUME = "{mode: rapid_then_upload, small_file_mb: 0, partsize_mb: 3, oss_endpoint: 'http://oss-cn-hangzhou/'}"
SCENARIOS = {
    "普通上传和通知": dict(files=FILES, reply=reply_mixed, oss=oss_mixed, notify=notify_mixed, upload=SMALL, on="both"),
    "断点续传": dict(files={"续.mkv": 3 * MIB + 9, "续（待重试）.mkv": 2 * MIB, "缺块.mkv": 4 * MIB, "失效.mkv": 2 * MIB + 1,
                            "传完没合并.mkv": MIB + 3},
                     reply=lambda name, n, form: go_upload(name), upload=RESUME, on="rapid_hit"),
    "上传时登录失效": dict(files={"甲.mkv": 50, "乙.mkv": 60}, reply=lambda name, n, form: go_upload(name),
                          oss=lambda key, step, n: fail(99, "请重新登录") if step == ("POST", "") else None,
                          upload=SMALL, on="both"),
    "上传时限流": dict(files={"甲.mkv": 50}, reply=lambda name, n, form: fail(590075, "操作太频繁") if n > 1 else go_upload(name),
                      upload=SMALL, on="both"),
    "仅秒传不续传": dict(files={"续.mkv": 3 * MIB + 9}, reply=lambda name, n, form: go_upload(name),
                        upload="{mode: rapid_only}", on="uploaded"),
}
# 这几个场景 Rust 版故意不同，见 KNOWN_DIFFERENCES，只检查 Rust：结果应当是 (状态, 说明)，和发给阿里云的请求
def one_block(reply_to_put) -> dict:
    """三块的文件，`reply_to_put(第几块)` 决定每一块的下场。"""
    return dict(files={"断.mkv": 2 * MIB + 5}, reply=lambda name, n, form: go_upload(name), upload=ALWAYS, on="both",
                oss=lambda key, step, n: reply_to_put(step[1]) if step[0] == "PUT" else None)


ALWAYS = SMALL.replace("small_file_mb: 2", "small_file_mb: 9")
BUSY = 503, b"<Error><Code>ServiceUnavailable</Code></Error>"
RUST_ONLY = {
    "一块都传不上去": (one_block(lambda part: BUSY),
                       ("待重试", "第 1 次异常，30 秒后重试：分块上传失败：HTTP Error 503: Service Unavailable ServiceUnavailable"),
                       ["uploads", "1", "1", "1", "1"]),
    "传了一块后一直不行": (one_block(lambda part: None if part == "1" else BUSY),
                           ("待重试", "上传中断（会接着传），N 秒后再试（不算重试次数）"), ["uploads", "1", "2", "2", "2", "2"]),
    "传坏了": (one_block(lambda part: (200, b"", {"ETag": '"00"'})),
               ("待重试", "第 1 次异常，30 秒后重试：分块上传失败：第 1 块传坏了：本地 MD5 是 X，阿里云收到的是 \"00\""), ["uploads", "1"]),
    "传一块时断开": (dict(files={"断.mkv": 2 * MIB + 5}, reply=lambda name, n, form: go_upload(name), on="both",
                          oss=lambda key, step, n: "断开" if step == ("PUT", "2") and n == 1 else None,
                          upload=ALWAYS),
                     ("已上传", "分块上传完成 → /T/剧"), ["uploads", "1", "2", "2", "3", ""]),
    "续传时暂时列不出分块": (dict(files={"续.mkv": 3 * MIB + 9}, reply=lambda name, n, form: go_upload(name),
                                  oss=lambda key, step, n: (503, b"") if step == ("GET", "") and key != "令牌" else None,
                                  upload=RESUME, on="both"),
                            ("待重试", "连不上 N，N 秒后再试（不算重试次数）"), [""]),
    "拿不到上传令牌": (dict(files={"甲.mkv": 50}, reply=lambda name, n, form: go_upload(name),
                          oss=lambda key, step, n: (200, b'{"StatusCode":"403","ErrorMessage":"x"}'), upload=SMALL, on="both"),
                      ("待重试", "第 1 次异常，30 秒后重试：分块上传失败：115 没有给出上传令牌： x"), []),
}
# 断点：文件名 → (状态, 云端已有的分块)
POINTS = {"续.mkv": ("上传中", [1, 2, 3]), "续（待重试）.mkv": ("待重试", [1]), "缺块.mkv": ("上传中", [1, 3]),
          "失效.mkv": ("上传中", None), "传完没合并.mkv": ("上传中", [1, 2])}


def seed_points(net: FakeCloud, db: Path, src: Path, names) -> None:
    """留下上次没传完的断点，当时的分块大小是 1 MB。"""
    st = storemod.Store(str(db))
    for name in names:
        status, have = POINTS[name]
        path, uid = src / "剧" / name, f"OLD{key_of(name)}"
        data, info = path.read_bytes(), path.stat()
        st.add(str(path), info.st_size, info.st_mtime)
        st.set(str(path), status=status, sha1=hashlib.sha1(data).hexdigest().upper(), stable_count=9, next_retry_at=0,
               upload_id=uid, upload_callback=json.dumps(CALLBACK), upload_partsize=MIB,
               upload_oss_url=f"https://old.oss-cn-shenzhen.aliyuncs.com/{key_of(name)}")
        if have is not None:
            net.uploads[uid] = {n: data[(n - 1) * MIB:n * MIB] for n in have}
    st.db.close()


def play(run: Run, lang: str, name: str, tmp: Path) -> dict:
    s = SCENARIOS.get(name) or RUST_ONLY[name][0]
    net = FakeCloud(s["reply"], s.get("oss"), s.get("notify"))
    home = tmp / f"{lang}-{[*SCENARIOS, *RUST_ONLY].index(name)}"
    src = home / "src"
    (src / "剧").mkdir(parents=True)
    for i, (f, size) in enumerate(s["files"].items()):
        (src / "剧" / f).write_bytes(content(f, size))
        os.utime(src / "剧" / f, (1_700_000_000 + i, 1_700_000_000 + i))
    if any(f in POINTS for f in s["files"]):
        seed_points(net, home / "state.db", src, s["files"])
    (home / "config.yaml").write_text(f"""
p115: {{cookie: '{COOKIE}'}}
paths: {{source: {src}, target_root: /T}}
state: {{db: {home}/state.db}}
scan: {{interval_seconds: 2, stable_rounds: 1}}
upload: {{concurrency: 1, init_min_interval: 0, cleanup_previous_versions: false, {s["upload"][1:]}
retry: {{interval_seconds: 1, max_count: 1, long_interval_seconds: 1200}}
notify: {{enabled: true, url: '{net.url}/', on: {s["on"]}, auth: 'Bearer x', timeout: 1, retries: 0}}
http: {{enabled: false}}
""", encoding="utf-8")
    code = serve(run, lang, name, home, net.url, len(s["files"]))
    net.srv.shutdown()
    rows = read_rows(home / "state.db", src)
    for r in rows.values():
        head, *notes = r["message"].split("｜")       # 通知和删源文件谁先谁后不一定
        head = re.sub(r"(登录失效[^（]*).*", r"\1", re.sub(r"b'(.*)'$", r"\1", head))
        r["message"] = [head, *sorted(notes)]
        r["upload_callback"] = json.loads(r["upload_callback"] or "null")
    log = (home / "log.txt").read_text(encoding="utf-8")
    return {"code": code, "rows": rows, "files": net.files, "calls": net.calls, "objects": net.objects, "log": log,
            "notes": sorted(net.notes, key=lambda n: n[4]["data"][0]["source_file"]), "problems": net.problems,
            "left": sorted(p.name for p in src.rglob("*.mkv"))}


def check_transfer(run: Run, tmp: Path) -> None:
    jobs = [(lang, name) for name in SCENARIOS for lang in ("py", "rs")] + [("rs", name) for name in RUST_ONLY]
    with ThreadPoolExecutor(min(len(jobs), 3 * (os.cpu_count() or 1))) as pool:
        out = dict(zip(jobs, pool.map(lambda j: play(run, *j, tmp), jobs), strict=True))
    for name, s in SCENARIOS.items():
        py, rs = out["py", name], out["rs", name]
        run.check(f"{name}：退出码、签名、日志里没有内部错误", ["Rust"], [(0, [], False)],
                  [(rs["code"], rs["problems"], "panicked" in rs["log"])])
        for part, title in (("rows", "库里的记录"), ("files", "秒传请求"), ("calls", "发给阿里云的请求"), ("objects", "云端的内容")):
            keys = sorted(py[part].keys() | rs[part].keys())
            run.check(f"{name}：{title}", keys, [py[part].get(k) for k in keys], [rs[part].get(k) for k in keys])
        run.check(f"{name}：通知", [n[4]["data"][0]["source_file"] for n in py["notes"]], py["notes"], rs["notes"])
        run.check(f"{name}：留在本地的文件", ["文件"], [py["left"]], [rs["left"]])
        # 两版一致还不够，内容必须真的对
        want = {key_of(f): hashlib.sha1(content(f, size)).hexdigest() for f, size in s["files"].items()}
        assert all(want[k] == v for k, v in rs["objects"].items()), f"{name}：云端拼出来的内容不对"
    for name, (_, *want) in RUST_ONLY.items():
        rs = out["rs", name]
        got = [[(r["status"], re.sub(r"[0-9a-f]{32}", "X", r["message"][0])), [c[1] for c in rs["calls"].get(key_of(f.removeprefix("剧/")), [])]]
               for f, r in rs["rows"].items()]
        run.check(f"{name}：只看 Rust 版的结果", ["结果", "签名"], [[want], []], [got, rs["problems"]])
    mixed, resume = out["rs", "普通上传和通知"], out["rs", "断点续传"]
    assert len(mixed["objects"]) == 5 and len(mixed["notes"]) == 8, (mixed["objects"], mixed["notes"], mixed["log"])
    assert len(resume["objects"]) == 5 and not resume["notes"], resume["log"]
    assert not out["rs", "仅秒传不续传"]["calls"], "仅秒传模式发了上传请求"


# ---------------- 扫码登录 ----------------

SCANNED = {"state": 1, "data": {"cookie": {"UID": "1_A", "CID": "2", "SEID": 'a"b\\c', "KID": "4"}}}
CONFIG = "# 说明\np115:\n  cookie: ''   # 粘贴在这里\n  app: {app}\npaths: {{source: /tmp, target_root: /T}}\n"
# 名字 → (身份, 每次查状态的回答, 换 cookie 的回答)
LOGINS = {
    "过期一次后成功": ("115ipad", [0, -1, None, 1, 1, 2], SCANNED),
    "手机上取消": ("tv", [1, -2], SCANNED),
    "115 拒绝": ("web", [2], {"state": 0, "code": 40101017, "message": "老乡验证失败！"}),
    "一直过期": ("ios", [-1, -1, -1], SCANNED),
    "没见过的状态": ("ipad", [7], SCANNED),
    **{f"身份 {app}": (app, [2], SCANNED) for app in ("ios", "qios", "ipad", "qipad", "windows", "mac", "linux", "desktop")},
}


class FakeLogin(Fake115):
    def __init__(self, script: list, result: dict):
        super().__init__(None)
        self.script, self.result, self.codes = list(script), result, 0

    def handle(self, h, body: bytes):
        path, agent = urllib.parse.urlsplit(h.path).path, h.headers.get("User-Agent") or ""
        # 只有按身份伪装的 User-Agent 要一样
        self.others.append((h.command, h.headers.get("X-Orig-Host"), h.path, h.headers.get("cookie") or None, body,
                            agent if re.match(r"(UP|Office)", agent) else ""))
        if path.endswith("/token/"):
            self.codes += 1
            data = {"uid": f"u{self.codes}", "time": 17, "sign": "s/+=", "qrcode": f"https://115.com/scan/dg-u{self.codes}"}
            return 200, json.dumps({"state": 1, "data": data}).encode()
        if path == "/get/status/":
            status = self.script.pop(0)
            return None if status is None else (200, json.dumps({"state": 1, "data": {"status": status}}).encode())
        return 200, json.dumps(self.result, ensure_ascii=False).encode()


def login(run: Run, lang: str, name: str, tmp: Path) -> dict:
    app, script, result = LOGINS[name]
    net = FakeLogin(script, result)
    home = tmp / f"login-{lang}-{list(LOGINS).index(name)}"
    home.mkdir()
    path = home / "config.yaml"
    path.write_text(CONFIG.format(app=app), encoding="utf-8")
    cmd = ([sys.executable, "-c", PY_DRIVER, str(APP), net.url, "login"] if lang == "py"
           else [str(run.dir / "examples" / "parity"), "login", net.url])
    out = subprocess.run(cmd, stdout=subprocess.PIPE, text=True, timeout=60,
                         env={**os.environ, "UPILOT_CONFIG": str(path), "HOME": str(home)})
    net.srv.shutdown()
    text = [t.replace(" ，", "，") for t in out.stdout.replace(str(home), "").splitlines() 
            if not re.match(r"\d{4}-\d\d-\d\d ", t)]                      # 去掉日志
    return {"code": out.returncode, "asked": net.others, "config": path.read_text(encoding="utf-8"),
            "mode": path.stat().st_mode & 0o777, "drawn": sum("▄" in t or "▀" in t or "█" in t for t in text),
            "said": [t for t in text if not re.fullmatch(r"[\s\xa0▀▄█]*", t)]}


def check_login(run: Run, tmp: Path) -> None:
    jobs = [(lang, name) for name in LOGINS for lang in ("py", "rs")]
    with ThreadPoolExecutor(min(len(jobs), 2 * (os.cpu_count() or 1))) as pool:
        out = dict(zip(jobs, pool.map(lambda j: login(run, *j, tmp), jobs), strict=True))
    for part, title in (("code", "退出码"), ("asked", "请求"), ("said", "提示"), ("config", "配置文件"), ("mode", "配置文件的权限")):
        run.check(f"扫码登录：{title}", list(LOGINS), [out["py", n][part] for n in LOGINS], [out["rs", n][part] for n in LOGINS])
    good = out["rs", "过期一次后成功"]
    assert good["code"] == 0 and good["drawn"] > 20, good
    assert yaml.safe_load(good["config"])["p115"]["cookie"] == 'UID=1_A; CID=2; SEID=a"b\\c; KID=4', good["config"]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--release", action="store_true", help="用 release 版比对")
    args = ap.parse_args()
    for k in ("P115_COOKIE", "UPILOT_SOURCE", "UPILOT_TARGET_ROOT"):
        os.environ.pop(k, None)
    run = Run("release" if args.release else "debug")
    with tempfile.TemporaryDirectory(prefix="upilot-parity-") as d:
        check_login(run, Path(d))
        check_transfer(run, Path(d))
    print("全部一致" if not run.failed else f"{run.failed} 组不一致")
    return 1 if run.failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
