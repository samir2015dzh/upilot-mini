"""用装好的 p115 官方库出题并给出答案，写成 tests/cases.txt 的格式，让我们的程序核对。

    python tools/p115_answers.py answers.txt && CASES=$PWD/answers.txt cargo test --test cases

包括：上传请求的加密和签名、应答的解密、错误码的分类。不联网。每周由 .github/workflows/p115-upstream.yml 运行。
"""
import ast
import errno
import json
import random
import sys
from pathlib import Path

import p115cipher
import p115client.client as api
from p115cipher.util import aes_cbc_encrypt
from p115client.exception import P115AuthenticationError, P115LoginError

rnd = random.Random()
lines = []


def add(cmd: str, question: str, answer: str) -> None:
    lines.append(f"{cmd}\t{question}\t⇒\t{answer}\n")


def hexes(n: int) -> str:
    return "".join(rnd.choices("0123456789ABCDEF", k=n))


def seal() -> None:
    names = ["a.mkv", "某剧 第1集+&=%~*'()!.mkv", "Ünï çödé/😀.mp4", "-_.txt"]
    for i in range(600):                    # 文件名长度各不相同，覆盖补齐到 16 字节的所有余数
        form = {"filename": "x" * (i % 40) + rnd.choice(names), "fileid": hexes(40),
                "filesize": rnd.choice([0, 1, rnd.randrange(1 << 40)]),
                "target": f"U_1_{rnd.randrange(10 ** 18)}", "path": "", "appid": 0, "topupload": "true",
                "sign_key": rnd.choice(["", hexes(8)]), "sign_val": rnd.choice(["", hexes(40)]),
                "appversion": api._app_version, "userid": rnd.randrange(1, 10 ** 10), "userkey": hexes(32)}
        t = rnd.randrange(1, 2 ** 32)
        p115cipher.time = lambda: t         # 签名里有当前时间，固定下来才能比
        out = p115cipher.make_upload_payload(dict(form))
        add("seal", json.dumps({**form, "t": t}), f"{out['params']['k_ec']} {bytes(out['data']).hex()}")


def decrypt() -> None:
    def literal(part: bytes) -> bytes:
        """只含字面量的 LZ4 块。"""
        n = len(part)
        more = b"\xff" * ((n - 15) // 255) + bytes([(n - 15) % 255]) if n >= 15 else b""
        return bytes([min(n, 15) << 4]) + more + part

    replies = [[b"\x50abcde\x05\x00" + b"\x50vwxyz"]]       # 真正压缩过的块，带回溯引用
    for _ in range(200):
        text = json.dumps({"status": 2, "m": "中文a" * rnd.randrange(3000)}, ensure_ascii=False).encode()
        replies.append([literal(text[i:i + 0x2000]) for i in range(0, len(text), 0x2000)])
    for blocks in replies:
        raw = b"".join(len(b).to_bytes(2, "little") + b for b in blocks)
        body = bytes(aes_cbc_encrypt(raw, p115cipher.AES_KEY, p115cipher.AES_IV))
        body += rnd.randbytes(rnd.choice([0, 12, 12, 5]))   # 真的应答在密文后面还带 12 字节
        add("decrypt", body.hex(), bytes(p115cipher.ecdh_aes_decrypt(body)).hex())


def check() -> None:
    """每个业务码 p115 当成哪一类错误。限流和「没有目录」是我们自己另外认的。"""
    ours = {590075: "限流", 10014: "没有目录"}
    source = ast.parse(Path(api.__file__).read_text(encoding="utf-8"))
    funcs = [f for f in source.body if isinstance(f, ast.FunctionDef) and f.name == "check_response"]
    patterns = [case.pattern for f in funcs for case in ast.walk(f) if isinstance(case, ast.match_case)]
    codes = {c.value for p in patterns for c in ast.walk(p) if isinstance(c, ast.Constant) and isinstance(c.value, int)}
    if len(codes) < 20:
        raise SystemExit("在 check_response 里没找到业务码，写法变了")
    for code in sorted(codes | {0, 5, 500, 123456}):
        for key in ("errno", "errNo", "code", "msg_code"):
            resp = {"state": False, key: code, "error": "x"}
            try:
                api.check_response(dict(resp))
                kind = "正常"
            except OSError as e:
                busy = e.errno in (errno.EAGAIN, errno.EBUSY)
                login = isinstance(e, (P115AuthenticationError, P115LoginError))
                kind = "登录失效" if login else "忙" if busy else "其他错误"
            add("check", json.dumps(resp), ours.get(code, kind))


seal()
decrypt()
check()
Path(sys.argv[1]).write_text("".join(lines), encoding="utf-8")
print(f"{len(lines)} 条")
