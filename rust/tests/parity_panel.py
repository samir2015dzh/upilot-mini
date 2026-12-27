"""面板的比对：同一串请求发给两版，应答、状态库、写回的配置文件都必须一样。约 20 秒。

    cd rust && cargo build --bins --examples && python tests/parity_panel.py

不联网。需要 requirements.txt 里的全部依赖。
"""
from __future__ import annotations

import argparse
import base64
import copy
import gzip
import http.client
import json
import logging
import os
import random
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from urllib.parse import quote

import yaml
from parity import Run
from parity_upload import CONTENT, COOKIE, Fake115, fail, ok

import config as cfgmod
import store as storemod
import webui

KNOWN_DIFFERENCES = """
- 上传模式不能选「秒传优先」：Rust 版还不支持普通上传，存下去的话下次就启动不了。
- 设置页在 Rust 版还不支持的几项下面多一句说明（NOTES）；核对同集的提示写明只演练。
- 带引号的 "false"：Python 设置页显示成开，Rust 显示成关（Rust 也确实按关处理）。
- 请求体上限 1 MB，超过时明确回 413；Python 是 4 MB，超过时当成空请求体。
- 写不了配置文件时 Rust 返回错误、内存里的设置也不变；Python 直接断开，但内存里已经改了。
"""
NOTES = ("upload.mode", "upload.cleanup_previous_versions", "notify.enabled")
# 比对时存过假 cookie，Rust 版会当真去连 115，所以一律改投到本机没人听的端口
NOWHERE = "http://127.0.0.1:9"
SWEEP_TEXT = "已开始同集核对（Rust 版目前只演练，结果只记录，不会删除）"


# ---------------- 写 YAML ----------------

def check_dump(run: Run) -> None:
    rnd = random.Random(3)
    words = ["yes", "on", "null", "~", "1", "010", "1.5", "1e3", "1:30", "0x1F", ".inf", ".5", "2024-01-02",
             "2024-01-02 03:04:05", "", " ", "a b", " a", "a ", "a: b", "a #b", "#a", "- a", "-", "---", "...", "=",
             "<<", "&a", "*a", "!a", "%a", "@a", "`a", "[a", "{a", "a,b", "?", "? a", "|", ">", "'", '"', "\\", "\n",
             "a\nb", "\t", "a\tb", "\x00", "\x7f", "\x85", "\u2028", "\ufeff", "中文", "UID=1; CID=2", "/a/b", "🔐", "é",
             "a\\nb", "y", "n", "+1", "1_000", "1.", "_", "._", "٣", "x" * 200, "word " * 60]

    def value(depth: int):
        kind = rnd.randrange(8 if depth < 4 else 6)
        if kind < 3:
            return rnd.choice(words)
        if kind == 3:
            return rnd.choice([True, False, None])
        if kind == 4:
            return rnd.choice([0, -5, 9844, 2 ** 62])
        if kind == 5:
            return rnd.choice([0.0, -0.5, 1e16, 1e-7, 1.5e300, 0.1])
        if kind == 6:
            return [value(depth + 1) for _ in range(rnd.randrange(4))]
        return {rnd.choice(words): value(depth + 1) for _ in range(rnd.randrange(4))}

    docs = [{**{w: i for i, w in enumerate(words)}, "all": words}, copy.deepcopy(cfgmod.DEFAULTS)]
    docs += [{"k": value(0), rnd.choice(words): value(0)} for _ in range(3000)]
    text = "".join(json.dumps(d) + "\n" for d in docs)
    out = run.tool("dump", text=text).split("\0")[:-1]
    run.check("写出的 YAML 能被 PyYAML 原样读回", docs, docs, [yaml.safe_load(o) for o in out])
    layout = [t.replace("'", "").replace('"', "").splitlines()       # Rust 版引号加得多一些
              for t in (yaml.safe_dump(docs[1], allow_unicode=True, sort_keys=False), out[1])]
    run.check("默认配置的排版与 PyYAML 相同", ["DEFAULTS"], layout[:1], layout[1:])


# ---------------- 两版各起一个 ----------------

def seed(db: Path, only: str | None) -> None:
    rnd = random.Random(5)
    st = storemod.Store(str(db))
    status = ["待处理", "处理中", "待秒传", "秒传中", "待重试", "待重试", "待上传", "上传中", "已上传", "已上传", "错误"]
    for i in range(120):
        s = only or rnd.choice(status)
        row = {"path": f"/src/剧{i % 7}/第{i}集 100%_a.mkv", "size": rnd.randrange(10 ** 11), "mtime": 1.7e9 + i / 8,
               "status": s, "retry_count": rnd.randrange(9), "created_at": 1.7e9, "updated_at": 1.7e9 + i,
               "next_retry_at": rnd.choice([None, 5.0, 9e9]) if s == "待重试" else None,
               "target_dir": rnd.choice([None, "", "/T/甲", "/T/乙", "/T/丙"]),
               "upload_mode": rnd.choice([None, "rapid", "normal"]), "message": rnd.choice([None, "<b>&", "命中"]),
               "sha1": rnd.choice([None, "AB" * 20]), "progress": rnd.choice([0, 50.5, 100])}
        st.db.execute(f"INSERT INTO files({', '.join(row)}) VALUES({', '.join('?' * len(row))})", [*row.values()])
    st.db.commit()
    for i in range(60):
        st.add_replacement(f"/T/{i}", f"新{i}", [f"旧{i}", '引"号'], "本地下载时间", i % 2 == 0, at=1.7e9 + i // 2)
    st.db.execute("UPDATE replacements SET removed='不是 JSON' WHERE id=59")
    st.db.execute("UPDATE replacements SET removed='' WHERE id=58")
    st.db.commit()
    st.db.close()


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Side:
    """其中一版：在自己的目录里跑，端口不同，其余一样。"""

    def __init__(self, run: Run, lang: str, home: Path, auth: dict, only: str | None = None):
        self.lang, self.home, self.port = lang, home, free_port()
        (home / "src").mkdir(parents=True)
        self.config = home / "config.yaml"
        self.config.write_text(yaml.safe_dump({
            "paths": {"source": str(home / "src"), "target_root": "/T", "map": [{"from": "a", "to": "/b"}]},
            "state": {"db": str(home / "state.db")}, "notify": {"url": "http://x"}, "自己加的": [1, {"a": "yes"}],
            "http": {"host": "127.0.0.1", "port": self.port, "auth": auth}}, allow_unicode=True), encoding="utf-8")
        seed(home / "state.db", only)
        if lang == "py":
            cfgmod.CONFIG_PATH, cfgmod.PORT_FILE = self.config, home / ".http_port"
            webui._FAILURES.clear()
            self.store = storemod.Store(str(home / "state.db"))
            self.state = {"scan_rounds": 0, "need_cookie": True}
            self.srv = webui.serve(cfgmod.load(), self.store, self.state)
        else:
            self.proc = start_rust([run.dir / "examples" / "parity", "run", NOWHERE], self.config, home, self.port)

    def ask(self, method: str, path: str, body: bytes | None, headers: dict) -> dict:
        con = http.client.HTTPConnection("127.0.0.1", self.port, timeout=20)
        con.request(method, path, body, {k: v.replace("{port}", str(self.port)) for k, v in headers.items()})
        r = con.getresponse()
        data = r.read()
        con.close()
        if r.getheader("Content-Encoding") == "gzip":
            data = gzip.decompress(data)
        out = {"code": r.status, "type": (r.getheader("Content-Type") or "").split(";")[0]}
        for k in ("Location", "WWW-Authenticate", "Cache-Control", "Content-Encoding", "Vary"):
            out[k] = r.getheader(k)
        if r.status == 501:                     # Python 标准库自己回的英文页面
            return {"code": 501}
        out["cookie"] = r.getheader("Set-Cookie")
        out["locked"] = r.getheader("Retry-After") is not None
        text = self.plain(data.decode())
        out["body"] = tidy(json.loads(text), self.lang) if out["type"] == "application/json" else tidy_text(text)
        return out

    def plain(self, text: str) -> str:
        """换掉两版本来就不同的目录和端口。"""
        text = text.replace(str(self.home), "HOME")
        return re.sub(rf'(value": ?|port: |127\.0\.0\.1:){self.port}\b', r"\g<1>1", text)

    def finish(self) -> tuple:
        """停掉，返回状态库和配置文件的内容。"""
        if self.lang == "py":
            self.srv.shutdown()
            self.srv.server_close()
            self.store.db.close()
        else:
            self.proc.send_signal(signal.SIGTERM)
            assert self.proc.wait(20) == 0, (self.home / "log.txt").read_text()
        con = sqlite3.connect(self.home / "state.db")
        con.row_factory = sqlite3.Row
        rows = [tidy(dict(r), self.lang) for r in con.execute("SELECT * FROM files ORDER BY path")]
        con.close()
        text = self.plain(self.config.read_text(encoding="utf-8"))
        for f in (self.config, self.home / "config.yaml.bak"):          # 里面有 cookie 和密码
            assert not f.exists() or f.stat().st_mode & 0o777 == 0o600, f
        return rows, yaml.safe_load(text), (self.home / ".http_port").read_text() == str(self.port)


def start_rust(cmd: list, config: Path, home: Path, port: int) -> subprocess.Popen:
    with open(home / "log.txt", "ab") as log:
        proc = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT, env={
            **os.environ, "UPILOT_CONFIG": str(config), "HOME": str(home)})
    deadline = time.time() + 20
    while time.time() < deadline and proc.poll() is None:
        try:
            socket.create_connection(("127.0.0.1", port), 1).close()
            return proc
        except OSError:
            time.sleep(0.05)
    raise SystemExit(f"Rust 版没起来：\n{(home / 'log.txt').read_text()}")


def tidy(o, lang: str):
    """去掉每次都不同的（刚发生的时间、扫描轮数）和已知的差别。"""
    if isinstance(o, list):
        return [tidy(x, lang) for x in o]
    if not isinstance(o, dict):
        return SWEEP_TEXT if o == "已开始同集核对，云端每集仅保留最新版" else o
    o = {k: tidy(v, lang) for k, v in o.items() if k not in ("server_time", "scan_rounds", "last_scan")}
    if isinstance(o.get("updated_at"), float) and abs(o["updated_at"] - time.time()) < 300:
        o["updated_at"] = "刚才"
    if o.get("key") in NOTES:
        o.pop("note", None)
    return o


def tidy_text(s: str) -> str:
    for n in range(50, 62):                     # 还剩几秒
        s = s.replace(f"请 {n} 秒后", "请 N 秒后").replace(f"in {n}s", "in Ns")
    return s


# ---------------- 请求 ----------------

def js(path: str, body, **headers) -> tuple:
    return "POST", path, json.dumps(body).encode(), {"Content-Type": "application/json", **headers}


def get(path: str, **headers) -> tuple:
    return "GET", path, None, {k.replace("_", "-"): v for k, v in headers.items()}


def basic(user: str, pwd: str) -> str:
    return "Basic " + base64.b64encode(f"{user}:{pwd}".encode()).decode()


def open_requests() -> list[tuple]:
    """没开登录时：所有页面、接口、任务操作、设置。"""
    p = quote("/src/剧3/第3集 100%_a.mkv")
    reqs = [get(x) for x in (
        "/", "/index.html", "/static/app.js", "/static/app.css", "/static/login.html", "/static/index.html",
        "/static/../config.yaml", "/static/x", "/nope", "/health", "/healthz", "/login", "/logout", "/api/status",
        "/status", "/status.json", "/api/config", f"/api/task?path={p}", "/api/task?path=x", "/api/task",
        "/api/tasks", "/api/tasks?limit=0", "/api/tasks?limit=9999&offset=5", "/api/tasks?limit=x&offset=-3",
        "/api/tasks?limit=&offset=", "/api/tasks?q=100%25_a", "/api/tasks?q=" + quote("甲"), "/api/tasks?q=_&limit=3",
        "/api/tasks?q=%27%22%25&limit=3", "/api/tasks?q=a+b", "/api/tasks?limit=2&limit=9", "/api/tasks?q=%zz")]
    reqs += [get(f"/api/tasks?limit=500&status={quote(s)}") for s in (
        "全部", "all", "进行中", "待上传", "已完成", "错误", "待重试", "没有这个")]
    reqs += [get("/api/status", Accept_Encoding=a) for a in ("gzip", "gzip;q=0", "br, *;q=0.1", "identity")]
    reqs += [("PUT", "/api/status", None, {}), ("DELETE", "/", None, {})]

    # 单个文件的操作
    for i, action in enumerate(("retry", "retry-now", "upload-now", "delete", "什么", "")):
        for k in range(i, 120, 17):
            reqs.append(js("/api/task", {"path": f"/src/剧{k % 7}/第{k}集 100%_a.mkv", "action": action}))
    reqs += [js("/api/task", b) for b in ({}, {"path": "x", "action": "retry"}, [], "x", {"path": 5}, None)]
    reqs += [js(f"/api/{x}", {}) for x in ("retry-now", "requeue", "pause", "resume", "scan", "sweep", "什么".encode().hex())]
    reqs += [("POST", "/api/pause", None, {}), get("/api/status"), ("POST", "/api/resume", None, {}),
             ("POST", "/logout", None, {}), ("POST", "/login", None, {}), get("/api/tasks?limit=500")]

    # 跨站请求
    evil = {"values": {"upload.delete_after_upload": True}}
    for h in ({"Sec-Fetch-Site": "cross-site"}, {"Sec-Fetch-Site": "same-site"}, {"Origin": "null"},
              {"Origin": "http://evil.example"}, {"Referer": "http://evil.example/x"}, {"Content-Type": "text/plain"},
              {"Content-Type": "application/x-www-form-urlencoded"}, {"Origin": "http://127.0.0.1:{port}.evil.com"},
              {"Origin": "ftp://127.0.0.1:{port}"}, {"Origin": "http://"}, {"Referer": "x"}):
        reqs.append(js("/api/config", evil, **h))
        reqs.append(("POST", "/logout", None, h))
    for h in ({"Sec-Fetch-Site": "same-origin"}, {"Sec-Fetch-Site": "none", "Origin": "http://evil.example"},
              {"Origin": "http://127.0.0.1:{port}"}, {"Referer": "https://127.0.0.1:{port}/x?y"},
              {"Origin": "https://nas.example.com", "X-Forwarded-Host": "NAS.example.com, b"},
              {"Content-Type": "Application/JSON; charset=utf-8"}):
        reqs.append(js("/api/scan", {}, **h))
    reqs += [js("/api/config", {"values": {"http.public_url": "https://media.example.org/x"}}),
             js("/api/scan", {}, Origin="https://media.example.org"), js("/api/scan", {}, Origin="http://media.example.org")]
    return reqs


def config_requests() -> list[tuple]:
    rnd = random.Random(11)
    fields = [f for g in cfgmod.FIELD_GROUPS for f in g["fields"]]
    keep = {"http.auth.enabled", "http.enabled", "paths.source", "http.auth.password", "p115.cookie_from",
            "p115.cookie", "upload.mode"}
    junk = ["", " ", "abc", "1", "0", "-1", "2.7", "1e3", "1_0", "inf", "nan", "1e400", "99999999999", 5, 2.5, -3, True,
            False, None, [], [1, " a "], {"a": 1}, "true", "是", "ON", "a, b；c，d;e\nf"]
    maps = ["a => /b", "a->b\n#x\n\n c/d/ => e ", "/a/=>/b", "\\a\\ => /b", "a", "a =>", "../a => /b", "a => /b/../c",
            "a..b => /c..d", "a => b => c", ["a => /b", "x"], "=> /b", "a => /中 文", "a => /b\r\nc => /d", 0]
    reqs = [js("/api/config", b) for b in (
        {}, {"values": 1}, {"values": {"没有": 1, "state.db": "/x"}}, {"values": {}}, [],
        {"values": {"p115.app": "tv", "scan.stable_rounds": "0"}},      # 有一项不对，另一项也不能改
        {"values": {"p115.cookie": " UID=1; CID=2 "}}, {"values": {"p115.cookie": ""}},
        {"values": {"notify.auth": "Basic \"x\\y\"\n#: '"}}, {"values": {"notify.auth": ""}, "clear": ["notify.auth"]},
        {"values": {"p115.cookie": ""}, "clear": ["p115.cookie"]})]
    reqs.append(get("/api/config"))
    for _ in range(500):
        some = rnd.sample([f for f in fields if f["key"] not in keep], rnd.choice([1, 1, 1, 2]))
        values = {}
        for f in some:
            good = {"map": maps, "select": [o["value"] for o in f.get("options", [])],
                    "bool": [True, False]}.get(f["type"], [f.get("min", 3), "7", "x"])
            values[f["key"]] = rnd.choice(good if rnd.random() < 0.6 else junk)
        reqs.append(js("/api/config", {"values": values}))
    return [*reqs, get("/api/config"), get("/api/status")]


def auth_requests(user: str, pwd: str) -> list[tuple]:
    reqs = [get(x) for x in ("/", "/x?a=1&b=/%20", "/api/status", "/health", "/login", "/login?next=/api/logs",
                             "/login?next=//e.com", "/static/app.js", "/logout", "/login?next=%22%3E%3Cscript%3E")]
    good = [get(f"/api/task?path=x&token={quote(pwd)}"), get("/api/task", Authorization=f"Bearer {pwd}")
            if pwd.isascii() else get("/api/task"), get("/api/task", Authorization=basic(user, pwd))]
    form = "application/x-www-form-urlencoded"

    def login(u, p, nxt="/api/logs", kind=form, **h):
        body = json.dumps({"username": u, "password": p, "next": nxt}).encode() if "json" in kind else \
            f"username={quote(u)}&password={quote(p)}&next={quote(nxt)}".encode()
        return "POST", "/login?next=/from-url", body, {"Content-Type": kind, **h}

    reqs += good
    reqs += [login(user, pwd), *[login(user, pwd, x) for x in ("//evil.com", "/\\evil.com", "/\t/evil.com", "/a\x7fb", "/a\x85b", "/a\\b")],
             login(user, pwd, "", "application/json"),
             login(user, "错"), login("<i>", pwd), login(user, pwd), login(user, pwd, Origin="http://evil.example")]
    reqs += [get("/api/task", Authorization=a) for a in ("Basic", "Basic !!!", "Bearer", basic("x", "y"), "Digest x")]
    reqs += good                                    # 清零
    reqs += [get("/api/task?token=x")] * 4 + [good[0]] + [get("/?token=x")] * 6     # 第 5 次锁住
    reqs += [*good, login(user, pwd), get("/"), get("/api/task"), get("/health"),
             # 默认不看转发头：换个来源也还是锁着
             get(f"/api/task?token={quote(pwd)}", X_Real_IP="9.9.9.9")]
    return reqs


def session(side: Side, user: str, pwd: str) -> str:
    body = f"username={quote(user)}&password={quote(pwd)}".encode()
    r = side.ask("POST", "/login", body, {"Content-Type": "application/x-www-form-urlencoded"})
    return r["cookie"].split(";")[0]


def check_requests(run: Run, tmp: Path) -> None:
    # 存 cookie 后 Rust 版会开始处理文件，所以改设置这组的状态库里只有传完的
    cases = [("不用登录", {}, open_requests()), ("改设置", {}, config_requests())]
    for mode in ("basic", "form"):
        for user, pwd in (("admin", "s3cret"), ("管理员", "密码🔐 a+b"), ("", "p")):
            auth = {"enabled": True, "mode": mode, "username": user, "password": pwd}
            cases.append((f"{mode} 登录（{user or '不限用户名'}）", auth, auth_requests(user, pwd)))
    proxy = {"enabled": True, "mode": "basic", "password": "p", "trust_forwarded_ip": True}
    guess = [get("/api/task?token=x", X_Real_IP=ip) for ip in ["1.1.1.1"] * 6 + ["2.2.2.2"]]
    cases.append(("在反向代理后面", proxy, [*guess, get("/api/task?token=x", X_Forwarded_For="1.1.1.1, 3.3.3.3")]))
    cases.append(("开了登录但没设密码", {"enabled": True, "mode": "form", "password": ""}, [get("/"), get("/login")]))
    for i, (name, auth, reqs) in enumerate(cases):
        sides = [Side(run, lang, tmp / f"{lang}{i}", auth, "已上传" if name == "改设置" else None) for lang in ("py", "rs")]
        if auth.get("mode") == "form" and auth.get("password"):
            # 一版发的会话，另一版也认；改了签名就不认
            both = [session(s, auth["username"], auth["password"]) for s in sides]
            both += ["upilot_session=" + webui.make_session("a", auth["password"], -1), both[0][:-1] + "x",
                     "upilot_session=.", "upilot_session=a.b", f"x=1; {both[1]}; y"]
            reqs = [get("/api/logs", Cookie=c) for c in both] + reqs + [get("/api/task", Cookie=c) for c in both]
        got = []
        for s in sides:
            out = [s.ask(*r) for r in reqs]
            for r, o in zip(reqs, out, strict=True):
                if o.get("cookie") and len(o["cookie"]) > 100:
                    o["cookie"] = o["cookie"].split(";", 1)[1]
                if r[1].startswith("/api/logs") and o["code"] == 200:
                    o["body"] = o["Content-Encoding"] = None
            got.append(out)
        run.check(f"{name}：应答", [r[:3] for r in reqs], *got)
        ends = [s.finish() for s in sides]
        run.check(f"{name}：状态库、配置文件、端口文件", ["库", "配置", "端口"], *map(list, ends))
        log = (sides[1].home / "log.txt").read_text()
        assert "panicked" not in log, log


# ---------------- 只有 Rust 版 ----------------

def check_hostile_input(run: Run, tmp: Path) -> None:
    """不合规矩的请求：要么说清楚，要么断开，服务都得好好的。"""
    side = Side(run, "rs", tmp / "hostile", {})

    def raw(data: bytes, wait: float = 5) -> bytes:
        with socket.create_connection(("127.0.0.1", side.port), wait) as s:
            try:
                s.sendall(data)
                s.shutdown(socket.SHUT_WR)
                return b"".join(iter(lambda: s.recv(65536), b""))
            except OSError:
                return b""

    head = b"POST /api/config HTTP/1.1\r\nContent-Type: application/json\r\n"
    cases = [
        (b"\x00\xff\xfe\r\n\r\n", b"400"), (b"GET / HTTP/1.1\r\n" + b"a: b\r\n" * 101 + b"\r\n", b"400"),
        (b"GET / HTTP/1.1\r\nA: " + b"x" * 70000 + b"\r\n\r\n", b"431"), (b"", b""), (b"GET / HT", b""),
        (head + b"Content-Length: 99999999999\r\n\r\n{}", b"413"), (head + b"Content-Length: 50\r\n\r\n{}", b"400"),
        (head + b"Content-Length: -5\r\n\r\n{}", b"400"), (head + b"Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n", b"411"),
        (head + b"Content-Length: 9\r\n\r\n" + b"[" * 9, b"400"),
        (head + b"Content-Length: 200000\r\n\r\n" + b"[" * 200000, b"400"),
        (head + b"Expect: 100-continue\r\nContent-Length: 13\r\n\r\n{\"values\":{}}", b"100"),
        (b"GET /api/tasks?limit=99999999999999999999&offset=9223372036854775807 HTTP/1.1\r\n\r\n", b"200"),
        (b"GET /%ff%00%zz?%ff=%00 HTTP/1.1\r\n\r\n", b"404"), (b"GET /api/task?path=%00%ff HTTP/1.1\r\n\r\n", b"404")]
    run.check("不合规矩的请求", [c[0][:60] for c in cases], [c[1] for c in cases],
              [raw(c[0])[9:12] for c in cases])
    rnd = random.Random(1)
    for _ in range(300):
        text = bytearray(head + b"Authorization: Basic YTpi\r\nContent-Length: 13\r\n\r\n{\"values\":{}}")
        for _ in range(rnd.randrange(1, 9)):
            text[rnd.randrange(len(text))] = rnd.randrange(256)
        raw(bytes(text))
    # 一堆发了一半就不动的连接，不能把面板占死
    stuck = [socket.create_connection(("127.0.0.1", side.port)) for _ in range(40)]
    for s in stuck:
        s.sendall(b"GET / HT")
    alive = side.ask(*get("/health"))["code"]
    for s in stuck:
        s.close()
    side.ask(*js("/api/config", {"values": {"upload.mode": "rapid_then_upload"}}))
    refused = side.ask(*js("/api/config", {"values": {"scan.interval_seconds": 9, "upload.mode": "rapid_then_upload"}}))
    shutil.rmtree(side.home / "src")
    _, cfg, _ = side.finish()
    log = (side.home / "log.txt").read_text()
    run.check("之后仍然正常；不支持的上传模式存不进去", ["还活着", "拒绝", "配置没变", "没有内部错误"],
              [200, 400, True, False], [alive, refused["code"], "upload" not in cfg or
              cfg["upload"]["mode"] == "rapid_only" and cfg["scan"]["interval_seconds"] == 30, "panicked" in log])


def check_live(run: Run, tmp: Path) -> None:
    """在面板上操作真的管用：对着假 115 从没有 cookie 开始跑，扫描间隔故意设成一小时。"""
    good_cookie = COOKIE.replace("SEID=s", "SEID=new")
    expired = True

    class Net(Fake115):
        def handle(self, h, body):
            if expired and h.headers.get("cookie") != good_cookie:
                return fail(99, "请重新登录")
            return super().handle(h, body)

    net = Net(lambda name, n, form: ok(status=2 if "命中" in name else 1, pickcode="pc1"), {})
    home, port = tmp / "live", free_port()
    (home / "src").mkdir(parents=True)
    names = ["命中.mkv", "没有.mkv"]
    for n, data in zip(names, list(CONTENT.values()), strict=False):
        (home / "src" / n).write_bytes(data)
        os.utime(home / "src" / n, (1.7e9, 1.7e9))
    (home / "config.yaml").write_text(yaml.safe_dump({
        "paths": {"source": str(home / "src"), "target_root": "/T"}, "state": {"db": str(home / "state.db")},
        "scan": {"interval_seconds": 3600, "stable_rounds": 1}, "http": {"host": "127.0.0.1", "port": port},
        "upload": {"init_min_interval": 0}}), encoding="utf-8")
    proc = start_rust([run.dir / "examples" / "parity", "run", net.url], home / "config.yaml", home, port)

    def ask(method, path, body=None, headers=None):
        con = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        con.request(method, path, body, headers or {})
        return json.loads(con.getresponse().read())

    def wait(what: str, cond) -> bool:
        deadline = time.time() + 10
        while time.time() < deadline:
            if cond(ask("GET", "/api/status")):
                return True
            time.sleep(0.1)
        print(f"等不到「{what}」：\n{(home / 'log.txt').read_text()}")
        return False

    def task(name: str) -> dict:
        return ask("GET", "/api/task?path=" + quote(str(home / "src" / name)))["task"]

    def save(**values):
        return ask(*js("/api/config", {"values": {k.replace("__", "."): v for k, v in values.items()}}))

    steps = [("没有 cookie 时只扫描", wait("扫到文件", lambda s: s["need_cookie"] and s["stats"]["total"]["count"] == 2))]
    save(p115__cookie=COOKIE)
    ask(*js("/api/scan", {}))
    steps.append(("旧 cookie 已失效", wait("登录失效", lambda s: s["auth_failed"] and not s["need_cookie"])))
    save(p115__cookie=good_cookie)
    ask(*js("/api/retry-now", {}))              # 不点的话等到期再试，最多 5 分钟，与 Python 版相同
    steps.append(("换了 cookie 接着传", wait("命中", lambda s: s["queue"].get("已上传") == 1 and not s["auth_failed"])))
    wait("没命中的在等", lambda s: s["queue"].get("待重试") == 1)
    path = str(home / "src" / "没有.mkv")
    before = len(net.files["没有.mkv"])
    ask(*js("/api/pause", {}))
    ask(*js("/api/task", {"path": path, "action": "upload-now"}))
    time.sleep(1)
    steps.append(("暂停时不处理", len(net.files["没有.mkv"]) == before))
    ask(*js("/api/resume", {}))
    steps.append(("恢复后马上处理", wait("又问一次", lambda s: len(net.files["没有.mkv"]) > before)))
    save(upload__concurrency=5, retry__interval_seconds=7777, paths__target_root="/新目录")
    wait("空闲", lambda s: s["queue"].get("待重试") == 1)
    before = len(net.files["没有.mkv"])
    ask(*js("/api/retry-now", {}))
    wait("再问一次", lambda s: len(net.files["没有.mkv"]) > before and s["queue"].get("待重试") == 1)
    row = task("没有.mkv")
    steps.append(("新设置马上生效", row["target_dir"] == "/新目录" and row["next_retry_at"] - time.time() > 7000))
    save(paths__source=str(home / "src2"))
    (home / "src2").mkdir()
    (home / "src2" / "命中.mkv").write_bytes(b"new")
    ask(*js("/api/scan", {}))
    steps.append(("换监控目录", wait("新目录里的也传了", lambda s: s["stats"]["total"]["count"] == 3)))
    steps.append(("日志看得到", any("秒传命中" in x["msg"] for x in ask("GET", "/api/logs")["logs"])))
    proc.send_signal(signal.SIGTERM)
    steps.append(("正常退出", proc.wait(20) == 0))
    steps.append(("假服务器没发现问题", net.problems == []))
    net.srv.shutdown()
    run.check("在面板上操作马上生效", [s[0] for s in steps], [True] * len(steps), [s[1] for s in steps])


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--release", action="store_true", help="用 release 版比对")
    args = ap.parse_args()
    for k in ("P115_COOKIE", "UPILOT_SOURCE", "UPILOT_TARGET_ROOT"):
        os.environ.pop(k, None)
    logging.disable(logging.CRITICAL)
    run = Run("release" if args.release else "debug")
    check_dump(run)
    with tempfile.TemporaryDirectory(prefix="upilot-parity-") as d:
        check_requests(run, Path(d))
        check_hostile_input(run, Path(d))
        check_live(run, Path(d))
    print("全部一致" if not run.failed else f"{run.failed} 组不一致")
    return 1 if run.failed else 0


if __name__ == "__main__":
    sys.exit(main())
