"""检查上游 p115 有没有改动我们用到的那部分代码。

    python tools/p115_upstream.py --report report.md

下载 constraints.txt 里锁定的版本和 PyPI 最新版，只比对 WATCH 列出的函数（忽略注释和说明文字）。
有变化时把差异写进 --report 指定的文件，没有变化就不生成。

只解析下载到的源码、绝不执行：所以只收 wheel（装 sdist 会运行里面的脚本），也不需要安装。
每周由 .github/workflows/p115-upstream.yml 运行。
"""
from __future__ import annotations

import argparse
import ast
import difflib
import hashlib
import re
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MAX_REPORT = 60_000             # GitHub 单条 issue 最多 65536 个字符

# 包 → {文件: [函数 / 类.方法 / 常量]}；值为 None 表示整个包都比（体积很小，且全部是协议代码）
WATCH: dict[str, dict[str, list[str]] | None] = {
    "p115client": {
        "p115client/client.py": [
            "_app_version", "check_response", "get_request",
            "ClientRequestMixin.request", "ClientRequestMixin.user_id",
            "ClientRequestMixin.login_qrcode_token", "ClientRequestMixin.login_qrcode_scan_status",
            "ClientRequestMixin.login_qrcode_scan_result",
            "P115Client.user_key", "P115Client.upload_info", "P115Client.upload_init",
            "P115Client.upload_file_init", "P115Client.fs_makedirs", "P115Client.fs_dir_getid2",
            "P115Client.fs_files", "P115Client.fs_delete",
        ],
        "p115client/util.py": ["complete_url", "get_user_key", "set_user_key"],
        "p115client/const.py": ["APP_TO_SSOENT", "SSOENT_TO_APP"],
        "p115client/tool/upload.py": ["P115MultipartUpload"],
    },
    "p115cipher": None,
    "p115oss": None,
}


def pinned(package: str) -> str:
    text = (ROOT / "constraints.txt").read_text(encoding="utf-8")
    m = re.search(rf"^{re.escape(package)}==(\S+)", text, re.M)
    if not m:
        raise SystemExit(f"constraints.txt 里没有 {package} 的版本")
    return m.group(1)


def fetch(package: str, version: str | None, dest: Path) -> tuple[str, dict[str, str]]:
    """下载一个 wheel，返回 (版本号, {包内路径: 源码})。"""
    dest.mkdir(parents=True)
    subprocess.run([sys.executable, "-m", "pip", "download", "-q", "--disable-pip-version-check",
                    "--no-deps", "--only-binary", ":all:", "-d", str(dest),
                    f"{package}=={version}" if version else package], check=True)
    wheel = next(dest.glob("*.whl"))
    with zipfile.ZipFile(wheel) as z:
        files = {n: z.read(n).decode("utf-8") for n in z.namelist() if n.endswith(".py")}
    return wheel.name.split("-")[1], files


def is_overload(node: ast.AST) -> bool:
    return any(isinstance(d, ast.Name) and d.id == "overload" for d in getattr(node, "decorator_list", []))


def strip_docs(tree: ast.AST) -> ast.AST:
    """去掉说明文字和 @overload 声明，只留真正执行的代码。"""
    for node in ast.walk(tree):
        body = getattr(node, "body", None)
        if not isinstance(body, list):
            continue
        body = [n for n in body if not is_overload(n)]
        body = [n for n in body if not (isinstance(n, ast.Expr) and isinstance(n.value, ast.Constant)
                                        and isinstance(n.value.value, str))]
        node.body = body or [ast.Pass()]
    return tree


def pick(tree: ast.Module, qualname: str) -> str:
    """取出一个定义的源码，找不到返回空串。"""
    nodes: list[ast.AST] = [tree]
    for part in qualname.split("."):
        nodes = [n for parent in nodes for n in getattr(parent, "body", []) if part in names_of(n)]
    return "\n".join(ast.unparse(n) for n in nodes)


def names_of(node: ast.AST) -> list[str]:
    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
        return [node.name]
    if isinstance(node, ast.AnnAssign):
        return [ast.unparse(node.target)]
    if isinstance(node, ast.Assign):
        return [ast.unparse(t) for t in node.targets]
    return []


def extract(files: dict[str, str], spec: dict[str, list[str]] | None) -> dict[str, str]:
    if spec is None:
        return {f: ast.unparse(strip_docs(ast.parse(src))) for f, src in files.items()}
    out = {}
    for f, names in spec.items():
        tree = strip_docs(ast.parse(files[f])) if f in files else ast.Module([], [])
        for n in names:
            out[f"{f} · {n}"] = pick(tree, n)
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--report", type=Path, required=True)
    args = ap.parse_args()

    versions, diffs, digest = [], [], hashlib.sha256()
    with tempfile.TemporaryDirectory() as d:
        for package, spec in WATCH.items():
            old_v, old_files = fetch(package, pinned(package), Path(d, package, "old"))
            new_v, new_files = fetch(package, None, Path(d, package, "new"))
            versions.append(f"| {package} | {old_v} | {new_v} |")
            old, new = extract(old_files, spec), extract(new_files, spec)
            missing = [k for k, v in old.items() if not v]
            if missing:
                # 名单写错或锁定版换过：不能当成「没变化」悄悄放过
                raise SystemExit("锁定版里找不到这些定义，请更新 WATCH：\n" + "\n".join(missing))
            for key in sorted(old.keys() | new.keys()):
                a, b = old.get(key, ""), new.get(key, "")
                digest.update(f"{key}\0{b}\0".encode())
                if a != b:
                    lines = difflib.unified_diff(a.splitlines(), b.splitlines(), old_v, new_v, lineterm="", n=2)
                    note = "" if b else "（新版里没有了：改名或移走）"
                    diffs.append(f"### `{key}`{note}\n\n~~~~~~diff\n" + "\n".join(lines) + "\n~~~~~~\n")
    print("\n".join(versions))
    if not diffs:
        print("我们用到的部分没有变化")
        return 0
    body = "\n".join([
        "上游 p115 改动了我们用到的代码。请看差异，判断要不要跟进；确认后再改代码、升级 `constraints.txt`。", "",
        "| 包 | 锁定版 | 最新版 |", "|---|---|---|", *versions, "",
        f"共 {len(diffs)} 处变化：", "", *diffs])
    if len(body) > MAX_REPORT:
        body = body[:MAX_REPORT] + "\n~~~~~~\n\n（太长，已截断；完整差异请在本地运行 tools/p115_upstream.py）\n"
    # 指纹只由新版内容决定，同一份改动不会每周重复提醒
    args.report.write_text(f"{body}\n<!-- p115-fingerprint: {digest.hexdigest()[:16]} -->\n", encoding="utf-8")
    print(f"有 {len(diffs)} 处变化，已写入 {args.report}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
