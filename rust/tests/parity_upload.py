"""秒传部分的比对：协议数据，以及两版各跑一遍完整流程。约 20 秒。

    cd rust && cargo build --examples && python tests/parity_upload.py

需要 requirements.txt 里的全部依赖：加密、签名和错误码以装着的 p115 为准，
所以装上最新版 p115 再跑，就能知道 Rust 版还对不对（每周检查就是这么做的）。

完整流程对着本机的假 115 服务器跑，比较两版发出的请求和最后库里的内容。
"""
from __future__ import annotations

import argparse
import ast
import hashlib
import json
import os
import random
import re
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import zlib
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from parity import APP, Run

import config as cfgmod
import store as storemod
import p115
import p115cipher
import p115client.client as p115api
import uploader
from p115cipher.util import aes_cbc_encrypt

KNOWN_DIFFERENCES = """
- 连不上 115、超时、HTTP 5xx：Python 按「没命中」计数，建目录时连续 3 次就标成「错误」；
  Rust 只推迟这个文件，不计数，网络恢复后自动继续。
- 请求有超时（连接 15 秒，整个请求 60 秒）；Python 没有设。
- 带引号写的 delete_after_upload: "false"：Python 当成开，Rust 当成关。
- 洗版：列目录被拒绝时 Rust 会记警告，Python 上传后的清理会当成空目录；
  两处同时清理一个目录时 Rust 会排队，已删的不再参与判断，免得同一集的两份都被删掉；
  删除时 115 忙、断网会原地重试，登录失效、断网或限流就停手，Python 每个只试一次、逐个试完；
  巡检时登录失效或断网，Rust 立刻停下、下次重来，Python 会把剩下的目录逐个试完并当成已查过。
- userkey：Python 存在主目录的缓存文件里，Rust 每次启动向 115 取一次。
- 服务器用 Set-Cookie 发来的 cookie：Python 会带上，Rust 不带。
- cookie_from 同步来的 cookie：Python 写进 config.yaml，Rust 只在内存里用。
"""


# ---------------- 协议 ----------------

def seal(payload: dict, t: int) -> tuple[str, bytes]:
    """用 p115cipher 生成请求，时间固定为 t。"""
    real, p115cipher.time = p115cipher.time, lambda: t
    try:
        out = p115cipher.make_upload_payload(dict(payload))
    finally:
        p115cipher.time = real
    return out["params"]["k_ec"], bytes(out["data"])


def encrypt_reply(plain: bytes) -> bytes:
    """按 115 的格式打包应答：每块是 2 字节长度加一个只含字面量的 LZ4 块，再做 AES。"""
    out = b""
    for i in range(0, len(plain), 0x2000):
        part = plain[i:i + 0x2000]
        n = len(part)
        head = bytes([min(n, 15) << 4])
        if n >= 15:
            head += b"\xff" * ((n - 15) // 255) + bytes([(n - 15) % 255])
        out += (len(head) + n).to_bytes(2, "little") + head + part
    return bytes(aes_cbc_encrypt(out, p115cipher.AES_KEY, p115cipher.AES_IV))


def error_codes() -> list[int]:
    """check_response 里单独处理的所有业务码。"""
    tree = ast.parse(Path(p115api.__file__).read_text(encoding="utf-8"))
    return sorted({c.value for f in tree.body if isinstance(f, ast.FunctionDef) and f.name == "check_response"
                   for case in ast.walk(f) if isinstance(case, ast.match_case)
                   for c in ast.walk(case.pattern) if isinstance(c, ast.Constant) and isinstance(c.value, int)})


def classify(resp: dict) -> str:
    try:
        p115api.check_response(resp)
    except OSError as e:
        flags = (p115.is_auth_error(e), p115.is_rate_limited(e), p115.is_soft_busy(e), p115.is_transient(e))
        return "\t".join([str(e), *(str(f).lower() for f in flags)])
    return f"ok\t{str(p115.is_rate_limited(resp)).lower()}"


def check_protocol(run: Run, *, exact: bool) -> None:
    """`exact=False` 时不比错误信息里的 errno 数字：新版 p115 常改它，但只要分类没变就不影响行为。"""
    rnd = random.Random(1)

    def compare(what: str, cmd: str, samples: list[dict], want: list[str]) -> None:
        text = "".join(json.dumps(s, ensure_ascii=False) + "\n" for s in samples)
        run.check(what, samples, want, run.tool(cmd, text=text).removesuffix("\n").split("\n"))

    def hexes(n: int) -> str:
        return "".join(rnd.choices("0123456789ABCDEF", k=n))

    names = ["a.mkv", "某剧 第1集+&=%~*'()!.mkv", "Ünï çödé/😀.mp4", "-_.txt"]
    samples, want = [], []
    for i in range(600):                    # 文件名长度各不相同，覆盖补齐到 16 字节的所有余数
        size = rnd.choice([0, 1, rnd.randrange(1 << 40)])
        p = {"filename": "x" * (i % 40) + rnd.choice(names), "fileid": hexes(40), "filesize": size,
             "target": f"U_1_{rnd.randrange(10 ** 18)}", "path": "", "appid": 0, "topupload": "true",
             "sign_key": rnd.choice(["", hexes(8)]), "sign_val": rnd.choice(["", hexes(40)]),
             "appversion": p115api._app_version, "userid": rnd.randrange(1, 10 ** 10), "userkey": hexes(32)}
        t = rnd.randrange(1, 2 ** 32)
        token, body = seal(p, t)
        samples.append({**p, "t": t})
        want.append(f"{token}\t{body.hex()}")
    compare("上传请求的加密和签名", "seal", samples, want)

    plains = [json.dumps({"status": rnd.choice([1, 2, 7]), "m": "中文a" * rnd.randrange(3000)},
                         ensure_ascii=False).encode() for _ in range(200)]
    blobs = [encrypt_reply(p) for p in plains]
    # 真正压缩过的块（带回溯引用），不只是字面量
    packed = b"\x50abcde\x05\x00" + b"\x50vwxyz"
    blobs.append(bytes(aes_cbc_encrypt(len(packed).to_bytes(2, "little") + packed,
                                       p115cipher.AES_KEY, p115cipher.AES_IV)))
    compare("应答的解密和解压", "decrypt", [{"hex": b.hex()} for b in blobs],
            [bytes(p115cipher.ecdh_aes_decrypt(b)).hex() for b in blobs])

    texts = ["", "请重新登录", "已达到当前访问上限，请稍后再试", "操作太频繁", "目录不存在", "目录名称已存在",
             "尚未执行完成", "it's", "a\"b'c\n"]
    codes = [*error_codes(), 0, 5, 405, 429, 500, 123456, "99", "590075", None]
    samples = [{"state": False, key: code, "error": rnd.choice(texts)}
               for code in codes for key in ("errno", "errNo", "code", "msg_code")]
    samples += [{"state": False, "code": code, "message": m} for code in (99, 1, 0) for m in texts]
    samples += [{"state": False, "error": m} for m in texts] + [{"state": False}, {}, {"state": True}]
    samples += [{"state": s, "status": 1, "msg": m} for s in (True, 1) for m in texts]
    samples += [{"status": s, "data": {"a": [1, None, True, 1.5]}} for s in (1, 2, 405, 429)]
    want = [classify(json.loads(json.dumps(s))) for s in samples]
    got = run.tool("check", text="".join(json.dumps(s) + "\n" for s in samples)).removesuffix("\n").split("\n")
    if not exact:
        want, got = ([re.sub(r"^\[Errno \d+\]", "[Errno]", line) for line in side] for side in (want, got))
    run.check("错误码的分类", samples, want, got)


# ---------------- 目录映射等纯函数 ----------------

def check_functions(run: Run) -> None:
    rnd = random.Random(2)

    def compare(what: str, cmd: str, samples: list[dict], want: list[str]) -> None:
        text = "".join(json.dumps(s, ensure_ascii=False) + "\n" for s in samples)
        run.check(what, samples, want, run.tool(cmd, text=text).removesuffix("\n").split("\n"))

    seg = ["Anime", "anime", "某剧", "S01", "a b", "..x", "x.."]
    roots = ["/T", "/T/", "T//x", "", "/", "/a/../b", "\\win\\x", "/T/./y", "/../z"]
    tos = ["/Other", "Other/", "", "/", "/x/../../y", " /sp "]
    samples = []
    for _ in range(4000):
        src = rnd.choice(["/media/src", "/media/src/", "/m//s", "/"])
        base = src if rnd.random() < 0.95 else "/elsewhere"
        parts = rnd.choices(seg, k=rnd.randrange(5))
        froms = ["", "/", "Anime", "/Anime/", "Anime/S01", "某剧//S01", " Anime "]
        samples.append({"source": src, "root": rnd.choice(roots),
                        "file": "/".join([base.rstrip("/"), *parts, "第1集.mkv"]),
                        "map": [{"from": rnd.choice(froms), "to": rnd.choice(tos)}
                                for _ in range(rnd.randrange(4))]})
    compare("本地目录到云端目录", "target", samples,
            [p115.resolve_upload_target(s["file"], s["source"], s["root"], s["map"]) for s in samples])

    secs = [-1, 0, 0.5, 1.5, 2.5, 89.4, 89.6, 90, 150, 3599, 3600, 5400, 9000, 172799, 172800, 216000, 1e7]
    compare("等待时间的说法", "wait", [{"s": s} for s in secs], [uploader.wait_text(s) for s in secs])

    ck = "UID=1_A1_2; CID=ab; SEID=cd; KID=ef"
    texts = [f"p115:\n  cookie: '{ck}'\n", json.dumps({"a": [{"b": ck}]}), f"x: 1\ny: [\"{ck} \", other]\n",
             "a:\n  UID: 1_A\n  CID: c\n  SEID: s\n", "a: {SEID: s, KID: k}\n", f"\tbad: [yaml\nc = \"{ck}\"\n",
             "nothing: here\n", "", "UID=only\n", '{\n\t"cookie": "' + ck + '"\n}', "a: UID=1; CID=2\nb: UID=3; CID=4\n"]
    want = []
    with tempfile.TemporaryDirectory() as d:
        for t in texts:
            Path(d, "c").write_text(t, encoding="utf-8")
            want.append(cfgmod.load_cookie_from(str(Path(d, "c"))))
    compare("从别的程序的配置里找 cookie", "cookie", [{"text": t} for t in texts], want)


# ---------------- 完整流程 ----------------

COOKIE = "UID=100_A1_1; CID=c; SEID=s; KID=k"


def read_body(h) -> bytes:
    if "chunked" not in (h.headers.get("Transfer-Encoding") or ""):
        return h.rfile.read(int(h.headers.get("Content-Length") or 0))
    out = b""
    while n := int(h.rfile.readline().split(b";")[0], 16):
        out += h.rfile.read(n)
        h.rfile.readline()
    h.rfile.readline()
    return out


class Fake115:
    """假 115：`reply(文件名, 第几次)` 决定每个文件的初始化结果。"""

    def __init__(self, reply, overrides: dict | None = None):
        self.reply, self.overrides = reply, overrides or {}
        self.files: dict[str, list] = {}        # 文件名 → 发来的初始化请求
        self.others: list = []                  # 其余请求
        self.problems: list[str] = []
        self.dirs: dict[str, int] = {}
        self.cloud: dict[str, list[dict]] = {}  # 目录 id → 里面已有的东西
        outer = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                return

            def do_GET(self):
                body = read_body(self)
                with lock:
                    out = outer.handle(self, body)
                if out is None:                 # 不回应，直接断开
                    self.close_connection = True
                    return
                status, data, *headers = out
                self.send_response(status)
                self.send_header("Content-Length", str(len(data)))
                for k, v in dict(*headers).items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)

            do_POST = do_PUT = do_GET

        lock = threading.Lock()
        self.srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.srv.daemon_threads = True
        self.srv.handle_error = lambda *a: None         # 对方断开很正常，不用打出来
        self.url = f"http://127.0.0.1:{self.srv.server_address[1]}"
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()

    def handle(self, h, body: bytes):
        host = h.headers.get("X-Orig-Host")
        path, _, query = h.path.partition("?")
        seen = {k: h.headers.get(k) for k in ("cookie", "user-agent", "referer", "content-type")}
        if path != "/4.0/initupload.php":
            self.others.append((h.command, host, h.path, tuple(seen.items()), body))
            if path in self.overrides:
                return self.overrides[path]
            if path == "/files/uploadinfo":
                return 200, b'{"state":true,"user_id":100,"userkey":"ABC123"}'
            if path == "/files/get_path_id":
                name = urllib.parse.parse_qs(query)["path"][0]
                self.dirs[name] = 1000 + len(name.encode())
                if len(self.dirs) % 2:          # 115 的两种应答形态
                    return 200, json.dumps({"state": True, "data": {"file_id": str(self.dirs[name])}}).encode()
                return 200, json.dumps({"state": True, "data": [{"id": 1}, {"id": self.dirs[name]}]}).encode()
            if path == "/files" and self.cloud:
                q = dict(urllib.parse.parse_qsl(query))
                rows, at = self.cloud.get(q["cid"]), int(q["offset"])
                if rows is None:
                    return fail(20001, "参数错误")
                page = rows[at:at + int(q["limit"])]
                return 200, json.dumps({"state": True, "count": len(rows), "data": page}).encode()
            if path == "/rb/delete":
                fid = dict(urllib.parse.parse_qsl(body.decode()))["fid"]
                for rows in self.cloud.values():
                    rows[:] = [r for r in rows if r.get("fid") != fid]
                return 200, b'{"state":true,"error":"","errno":""}'
            return 404, b""

        form = dict(urllib.parse.parse_qsl(self.open_request(body).decode()))
        name, t = form["filename"], int(form.pop("t"))
        # 用真正的 p115cipher 按同样的内容和时间重做一遍，必须逐字节相同
        fields = {k: v for k, v in form.items() if k not in ("sig", "token")}
        fields.update(userid=int(form["userid"]), filesize=int(form.get("filesize", 0)),
                      sign_key=form.get("sign_key", ""), sign_val=form.get("sign_val", ""))
        token, want = seal(fields, t)
        if want != body or query != "k_ec=" + urllib.parse.quote(token):
            self.problems.append(f"{name}：请求的加密或签名不对")
        if abs(t - time.time()) > 5:
            self.problems.append(f"{name}：时间戳不对")
        calls = self.files.setdefault(name, [])
        calls.append((h.command, host, path, tuple(seen.items()), tuple(sorted(fields.items()))))
        out = self.reply(name, len(calls), form)
        if self.cloud:                          # 洗版场景里全部命中：传上去的马上就能列出来
            self.cloud.get(form["target"].removeprefix("U_1_"), []).append(
                cloud_file(name, 900, pc=f"pc{len(name)}", s=int(form["filesize"])))
        return out

    @staticmethod
    def open_request(body: bytes) -> bytes:
        from p115cipher.util import aes_cbc_decrypt
        return bytes(aes_cbc_decrypt(body, p115cipher.AES_KEY, p115cipher.AES_IV))


def ok(**kv):
    return 200, encrypt_reply(json.dumps(kv, ensure_ascii=False).encode())


def fail(code: int, error: str, **kv):
    return 200, json.dumps({"state": False, "errno": code, "error": error, **kv}, ensure_ascii=False).encode()


CONTENT = {n: random.Random(n).randbytes(3000) for n in (
    "命中.mkv", "要校验.mkv", "没命中.mkv", "第二次命中.mkv", "忙.mkv", "忙一次.mkv", "目录没了.mkv",
    "乱码应答.mkv", "拒绝.mkv", "明文应答.mkv", "S01E01 #1+&?.mkv")}


def normal(name: str, n: int, form: dict):
    hit = ok(status=2, statuscode=0, pickcode="pc" + str(len(name)))
    miss = ok(status=1, statuscode=0, pickcode="pc")
    if name == "要校验.mkv":
        if n == 1:
            return ok(status=7, sign_key="K1", sign_check="5-1200")
        good = hashlib.sha1(CONTENT[name][5:1201]).hexdigest().upper()
        return hit if form.get("sign_val") == good and form.get("sign_key") == "K1" else ok(status=8)
    if name == "没命中.mkv" or name == "第二次命中.mkv" and n == 1:
        return miss
    if name == "忙.mkv" or name == "忙一次.mkv" and n == 1:
        return fail(990009, "上一个操作尚未执行完成")
    if name == "目录没了.mkv" and n == 1:
        return fail(10014, "目录不存在")
    if name == "乱码应答.mkv":
        return 200, b"<html>gateway</html>"
    if name == "拒绝.mkv":
        return 403, b""
    if name == "明文应答.mkv":
        return 200, b'{"status":2,"data":{"file_id":"77"}}'
    return hit


# ---- 洗版场景：云端已有的旧版本，本地新下载的，以及库里以前传过的 ----

def cloud_file(name: str, minute: int, **kv) -> dict:
    return {"n": name, "fid": str(zlib.crc32(f"{name}{minute}".encode())), "te": 1_700_000_000 + 60 * minute,
            "pc": f"old{minute}", "s": 5, **kv}


REPLACE = {"剧/甲剧 S01E01.2160p.mkv": 1, "剧/甲剧 第2集.mkv": 2, "剧/花絮.mkv": 3, "剧/甲剧 S01E04.v2.mkv": 4,
           "剧/乙剧 S01E05.mkv": 5, "动画 A+B/S01/丙剧 S01E01.mkv": 6, "坏/甲剧 S01E01.mkv": 7}


def cloud_before() -> dict[str, list[dict]]:
    """目录 id 由假服务器按路径长度定：/T/剧 是 1006，/动画 & 更多/S01 是 1020。"""
    filler = [cloud_file(f"说明{i}.txt", i) for i in range(1300)]         # 超过一页，旧版本在第二页
    return {
        "1006": [cloud_file("甲剧 S01E01.1080p.mkv", 1), cloud_file("甲剧 S01E01.720p.mp4", 2),
                 cloud_file("甲剧 第2集 1080p.mkv", 950),                 # 云端这份反而更新：让位
                 *[cloud_file(f"甲剧 S01E04.{i}.mkv", i) for i in range(4)],   # 超过上限 3 个
                 cloud_file("甲剧 S01E05.mkv", 1)],                       # 不同的剧
        "1020": [*filler, cloud_file("丙剧 S01E01.720p.mkv", 3)],
        # 巡检的目录：2000 往下有 2001，2001 往下有 2002，2002 列不出来
        "2000": [cloud_file("丁剧 S01E01.mkv", 1), cloud_file("丁剧 S01E01.REPACK.mkv", 1), {"cid": "2001", "n": "S01"}],
        "2001": [cloud_file("丁剧 S01E02.mkv", 8, pc="seed1"), cloud_file("丁剧 S01E02.HDR.mkv", 7, pc="seed2"),
                 {"cid": "2002", "n": "坏目录"}],
    }


def seed_replace(db: Path) -> int:
    """以前传过的记录，返回条数。丁剧 S01E02 云端时间和本地下载时间的先后相反。"""
    st = storemod.Store(str(db))
    for i, name in enumerate(("丁剧 S01E02.mkv", "丁剧 S01E02.HDR.mkv"), 1):
        st.add(f"/gone/{name}", 5, 1000.0 + i)
        st.set(f"/gone/{name}", status="已上传", file_id=f"seed{i}", target_dir="/老剧")
    st.cid_set("/老剧", 2000)
    st.db.close()
    return 2


def always(reply):
    return lambda name, n, form: reply


SCENARIOS = {
    "各种应答": (normal, {}, "upload.delete_after_upload"),
    "洗版": (lambda name, n, form: ok(status=2, pickcode=f"pc{len(name)}"), {}, "upload.delete_after_upload"),
    "洗版（仅记录）": (lambda name, n, form: ok(status=2, pickcode=f"pc{len(name)}"), {}, ""),
    "洗版（删不掉）": (lambda name, n, form: ok(status=2, pickcode=f"pc{len(name)}"),
                {"/rb/delete": fail(20001, "参数错误")}, ""),
    "登录失效": (always(fail(99, "请重新登录")), {}, ""),
    "登录失效（建目录时）": (normal, {"/files/get_path_id": fail(990001, "登录超时")}, ""),
    "登录失效（取 userkey 时）": (normal, {"/files/uploadinfo": fail(99, "请重新登录")}, ""),
    "限流（业务码）": (always(fail(590075, "操作太频繁，请稍候再试")), {}, ""),
    "限流（正文里）": (always(ok(status=1, message="已达到当前访问上限")), {}, ""),
    "限流（HTTP 405）": (always((405, b"")), {}, ""),
    "建目录失败": (normal, {"/files/get_path_id": fail(20001, "参数错误")}, ""),
    "断网": (always(None), {}, ""),
    "服务器 502": (always((502, b"")), {}, ""),
}
RUN_LIMIT = 90           # 最多跑这么多秒


def settled(db: Path, count: int) -> bool:
    """每个文件都有了结果，或者 5 秒内不会再动。"""
    if not db.exists():
        return False
    con = sqlite3.connect(db)
    try:
        rows = con.execute("SELECT status, next_retry_at FROM files").fetchall()
    except sqlite3.OperationalError:            # 表还没建好
        return False
    finally:
        con.close()
    return len(rows) == count and all(
        s in ("已上传", "错误") or s == "待重试" and (t or 0) > time.time() + 5 for s, t in rows)

# Python 版的请求也改投到假服务器，其余全是真代码
PY_DRIVER = """
import sys, urllib.parse
sys.path.insert(0, sys.argv[1]); sys.dont_write_bytecode = True
import urllib3_future_request as u3
gateway, real = sys.argv[2], u3.request
def request(url="", *a, headers=None, **kw):
    u = urllib.parse.urlsplit(str(url))
    return real(gateway + u._replace(scheme="", netloc="").geturl(), *a,
                headers={**dict(headers or {}), "x-orig-host": u.netloc}, **kw)
u3.request = request
import main, time
main.SWEEP_INTERVAL = min(300, time.monotonic() / 2)    # 刚开机的机器上，第一次巡检也要马上跑
sys.argv = ["main.py", *(sys.argv[3:] or ["run"])]
raise SystemExit(main.main())
"""


def serve(run: Run, lang: str, name: str, home: Path, url: str, count: int) -> int:
    """让一版一直跑到 `count` 个文件都有结果，返回退出码。"""
    cmd = ([sys.executable, "-c", PY_DRIVER, str(APP), url] if lang == "py"
           else [str(run.dir / "examples" / "parity"), "run", url])
    with open(home / "log.txt", "wb") as log:
        proc = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT,
                                env={**os.environ, "UPILOT_CONFIG": str(home / "config.yaml"),
                                     "HOME": str(home)})     # p115client 把 userkey 存在主目录里
        deadline = time.time() + RUN_LIMIT
        while proc.poll() is None and not settled(home / "state.db", count):
            if time.time() > deadline:
                proc.kill()
                raise SystemExit(f"{lang} 在「{name}」里 {RUN_LIMIT} 秒还没跑完：\n{(home / 'log.txt').read_text()}")
            time.sleep(0.3)
        time.sleep(3)                           # 再多跑一轮：不该有新的请求
        proc.send_signal(signal.SIGTERM)
        return proc.wait(20)


def read_rows(db: Path, src: Path) -> dict[str, dict]:
    """库里的记录，去掉每次都不同的部分。"""
    con = sqlite3.connect(db)
    con.row_factory = sqlite3.Row
    rows = {}
    for r in map(dict, con.execute("SELECT * FROM files")):
        rel = r.pop("path").removeprefix(f"{src}/")
        for k in ("ino", "created_at"):
            r.pop(k)
        wait = r.pop("next_retry_at")
        updated = r.pop("updated_at")
        wait = None if wait is None else max(0, wait - updated)
        r["first_failed_at"] = r["first_failed_at"] is not None
        if "不算重试次数" in (r["message"] or ""):       # 等多久是随机的，只看在不在范围内
            low, high = (0, 60) if "限制" in r["message"] else (55, 91)
            r["message"], wait = re.sub(r"\d+", "N", r["message"]), low <= (wait or 0) <= high
        elif wait is not None:
            wait = 0 if r["status"] == "已上传" else round(wait)    # 传完后这一列只是上次留下的
        rows[rel] = {**r, "wait": wait}
    con.close()
    return rows


def play(run: Run, lang: str, name: str, tmp: Path) -> dict:
    """让一版跑完一个场景，返回它发出的请求和库里的内容。"""
    reply, overrides, delete = SCENARIOS[name]
    net = Fake115(reply, overrides)
    home = tmp / f"{lang}-{list(SCENARIOS).index(name)}"
    src = home / "src"
    replace = name.startswith("洗版")
    files = {f"{'动画 A+B/S01' if i % 2 else '剧'}/{f}": data for i, (f, data) in enumerate(CONTENT.items())
             if i < 4 or reply is normal and not overrides}
    if replace:
        files = {f: bytes([i]) * 100 for f, i in REPLACE.items()}
        net.cloud = cloud_before()
    for i, (f, data) in enumerate(files.items()):
        (src / f).parent.mkdir(parents=True, exist_ok=True)
        (src / f).write_bytes(data)
        os.utime(src / f, (1_700_000_000 + i, 1_700_000_000 + i))
    seeds = seed_replace(home / "state.db") if replace else 0
    if len(files) > 4 and not replace:
        os.link(src / "剧/没命中.mkv", src / "剧/硬链接.mkv")
    (home / "config.yaml").write_text(f"""
p115: {{cookie: '{COOKIE}'}}
paths: {{source: {src}, target_root: /T, map: [{{from: 动画 A+B, to: /动画 & 更多}}]}}
state: {{db: {home}/state.db}}
scan: {{interval_seconds: 2, stable_rounds: 1}}
upload: {{concurrency: 1, init_min_interval: 0, transient_retries: 1, cleanup_previous_versions: {json.dumps(replace)},
          cleanup_dry_run: {json.dumps(name == '洗版（仅记录）')}, delete_after_upload: {'true' if delete else 'false'}}}
retry: {{interval_seconds: 1, max_count: 2, long_interval_seconds: 1200, long_backoff: [[0, 1800]]}}
http: {{enabled: false}}
""", encoding="utf-8")
    code = serve(run, lang, name, home, net.url, seeds + len(list(src.rglob("*.mkv"))))
    net.srv.shutdown()

    rows = read_rows(home / "state.db", src)
    con = sqlite3.connect(home / "state.db")
    cids = con.execute("SELECT k, v FROM meta ORDER BY k").fetchall()
    replaced = con.execute("SELECT dir, kept, removed, basis, dry FROM replacements ORDER BY dir, kept, id").fetchall()
    con.close()
    return {"code": code, "replaced": [tuple(r) for r in replaced], "rows": rows, "cids": [tuple(c) for c in cids],
            "left": sorted(p.name for p in src.rglob("*.mkv")), "files": net.files, "problems": net.problems,
            "others": sorted(net.others), "log": (home / "log.txt").read_text(encoding="utf-8")}


# 这两个场景 Rust 版故意不同，见 KNOWN_DIFFERENCES：不计数、不标「错误」，只推迟
UNREACHABLE = ("断网", "服务器 502")


def check_flow(run: Run, tmp: Path) -> None:
    jobs = [(lang, name) for name in SCENARIOS for lang in ("py", "rs")]
    with ThreadPoolExecutor(min(len(jobs), 3 * (os.cpu_count() or 1))) as pool:
        out = dict(zip(jobs, pool.map(lambda j: play(run, *j, tmp), jobs), strict=True))
    for name in SCENARIOS:
        py, rs = out["py", name], out["rs", name]
        assert rs["files"] or rs["others"], f"{name}：一个请求都没发，比对没有意义\n{rs['log']}"
        run.check(f"{name}：退出码、加密、日志里没有内部错误", ["Rust"], [(0, [], False)],
                  [(rs["code"], rs["problems"], "panicked" in rs["log"])])
        if name in UNREACHABLE:
            rows = rs["rows"].values()
            run.check(f"{name}：只推迟，不计数", list(rs["rows"]), [("待重试", 0, True)] * len(rows),
                      [(r["status"], r["retry_count"], r["wait"]) for r in rows])
            continue
        for part, title in (("rows", "库里的记录"), ("files", "秒传请求")):
            keys = sorted(py[part].keys() | rs[part].keys())
            run.check(f"{name}：{title}", keys, [py[part].get(k) for k in keys], [rs[part].get(k) for k in keys])
        parts = ("others", "cids", "left", "replaced")
        run.check(f"{name}：其他请求、目录缓存、留在本地的文件、洗版记录", ["请求", "缓存", "文件", "洗版"],
                  [py[k] for k in parts], [rs[k] for k in parts])
    # (洗版记录, 其中标着仅记录的, 删除请求)
    counts = {n: (len(r["replaced"]), sum(x[-1] for x in r["replaced"]), sum("/rb/delete" in x[2] for x in r["others"]))
              for (lang, n), r in out.items() if lang == "rs" and n.startswith("洗版")}
    assert counts == {"洗版": (4, 0, 5), "洗版（仅记录）": (4, 4, 0), "洗版（删不掉）": (0, 0, 5)}, counts
    first = out["rs", "各种应答"]
    status = {k.rsplit("/", 1)[-1]: r["status"] for k, r in first["rows"].items()}
    assert status["要校验.mkv"] == status["第二次命中.mkv"] == "已上传" and status["忙.mkv"] == "待重试", status


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--release", action="store_true", help="用 release 版比对")
    ap.add_argument("--protocol", action="store_true", help="只比加密、签名和错误码的分类（每周用最新版 p115 跑）")
    args = ap.parse_args()
    for k in ("P115_COOKIE", "UPILOT_SOURCE", "UPILOT_TARGET_ROOT"):
        os.environ.pop(k, None)
    run = Run("release" if args.release else "debug")
    check_protocol(run, exact=not args.protocol)
    if not args.protocol:
        check_functions(run)
        with tempfile.TemporaryDirectory(prefix="upilot-parity-") as d:
            check_flow(run, Path(d))
    print("全部一致" if not run.failed else f"{run.failed} 组不一致")
    return 1 if run.failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
