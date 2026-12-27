"""逐项比对 Rust 版和 Python 版：同样的输入，结果必须一样。

    cd rust && cargo build --examples --bins && python tests/parity.py

只需要 PyYAML。秒传和洗版在 parity_upload.py、parity_cleanup.py。Python 版是标准答案；故意与它不同的地方集中写在 KNOWN_DIFFERENCES。
改了 app/ 下的字段表或默认值后，用 --export 重新导出 rust/data/*.json。
"""
from __future__ import annotations

import argparse
import copy
import datetime
import json
import os
import random
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

RUST = Path(__file__).resolve().parent.parent
APP = RUST.parent / "app"
sys.dont_write_bytecode = True
sys.path.insert(0, str(APP))

import config as cfgmod  # noqa: E402
import episode  # noqa: E402
import store as storemod  # noqa: E402
import yaml  # noqa: E402

KNOWN_DIFFERENCES = """
- 后缀列表写成一行（include_suffixes: .mkv, .mp4）：Python 会拆成单个字符，结果什么都扫不到；Rust 按逗号拆开。
- 文件名不是 UTF-8：Python 整轮扫描报错中断；Rust 跳过这个文件并记警告。
- 整个文件用 Tab 开头缩进：Python 报语法错误；Rust 能读。
- 数字项写成 null：Python 扫描时报错；Rust 用默认值。
"""


class Run:
    def __init__(self, profile: str):
        self.dir = RUST / "target" / profile
        self.bin = self.dir / "upilot-mini"
        self.failed = 0

    def tool(self, *args: str, text: str = "", env: dict | None = None) -> str:
        r = subprocess.run([self.dir / "examples" / "parity", *args], input=text.encode(),
                           stdout=subprocess.PIPE, env={**os.environ, **(env or {})}, check=True)
        return r.stdout.decode()

    def check(self, what: str, samples, want: list, got: list) -> None:
        if len(want) != len(got):
            self.failed += 1
            print(f"✗ {what}：条数不同，Python {len(want)}，Rust {len(got)}")
            return
        bad = [(s, w, g) for s, w, g in zip(samples, want, got, strict=True) if w != g]
        print(f"{'✗' if bad else '✓'} {what}：{len(want)} 项，{len(bad)} 项不同")
        self.failed += bool(bad)
        for s, w, g in bad[:5]:
            print(f"    样本   {s!r}\n    Python {w!r}\n    Rust   {g!r}")


# ---------------- 数据文件和表结构 ----------------

def data_files() -> dict[str, object]:
    return {"defaults.json": cfgmod.DEFAULTS, "fields.json": cfgmod.FIELD_GROUPS}


def export() -> None:
    for name, obj in data_files().items():
        (RUST / "data" / name).write_text(
            json.dumps(obj, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def check_static(run: Run) -> None:
    names = list(data_files())
    run.check("内置数据文件（不同就跑 --export）", names,
              [json.loads(json.dumps(o)) for o in data_files().values()],
              [json.loads((RUST / "data" / n).read_text(encoding="utf-8")) for n in names])
    run.check("建表语句", ["schema.sql", "schema_post.sql"],
              ["\n" + (RUST / "src" / n).read_text(encoding="utf-8")
               for n in ("schema.sql", "schema_post.sql")],
              [storemod.DDL, storemod.POST_MIGRATE_DDL])


# ---------------- 集数识别 ----------------

def file_names() -> list[str]:
    rnd = random.Random(7)
    title = ["Show.Name", "某剧", "[字幕组] Show", "Alpha", "Movie (2012)", "S.W.A.T", "e.g",
             "第一季 某剧", "１２", "İstanbul", "The Show 2024", "日本語 ドラマ", "甲剧（2026）", ""]
    mark = ["S01E02", "s1e2", "S01E01-E02", "S01E01-1080p", "S01E01E02", "1x02", "1920x1080",
            "第12集", "第 十二 话", "第一百零五集", "第二季 第三集", "EP05", "E05", "E01-E02", "SP01",
            "Special 3", "Season 1 Episode 2", " - 05 ", " - 05v2 ", " - 2012 ", "S02 EP05", "S00E01",
            "S01E00", "x264", "E1200", "S01.E03", "S01_E04", "第十季", "第两千零一集", "S０１E０２", "第零集"]
    tail = ["1080p", "2160p.WEB-DL", "PROPER", "v2", "[1080p]", "【4K】", "H.265", "", "HDR10",
            "REPACK v3", "10bit", "real"]
    ext = [".mkv", ".mp4", ".MKV", ".ts", ".srt", ".m2ts", ""]
    sep = [" ", ".", "_", " - ", "-"]
    names = {rnd.choice(title) + rnd.choice(sep) + rnd.choice(mark) + rnd.choice(sep)
             + rnd.choice(tail) + rnd.choice(ext) for _ in range(40000)}
    names |= {"..mkv", ".mkv", "a..mkv", "a.b/c", "a/.S01E01.mkv", "...S01E01.mkv"}
    return sorted(names)


def check_episode(run: Run) -> None:
    names = file_names()
    want = []
    for n in names:
        ep = episode.parse_episode(n)
        fields = (ep.key, ep.title, "|".join(sorted(ep.tokens))) if ep else ("", "", "")
        want.append("\t".join([*fields, str(episode.version_score(n))]))
    got = run.tool("episode", text="\n".join(names) + "\n").splitlines()
    run.check("集数、剧名和修订标记", names, want, got)

    rnd = random.Random(8)
    videos = [n for n in names if episode.parse_episode(n)]
    pairs = [(rnd.choice(videos), rnd.choice(videos)) for _ in range(20000)]
    dirs = [[rnd.choice(videos) for _ in range(rnd.randrange(2, 14))] for _ in range(4000)]
    for mode in episode.TITLE_MATCH_MODES:
        episode.set_title_match(mode)
        want = [str(episode.titles_compatible(episode.parse_episode(a), episode.parse_episode(b))).lower()
                for a, b in pairs]
        got = run.tool("titles", mode, text="".join(f"{a}\t{b}\n" for a, b in pairs)).splitlines()
        run.check(f"剧名兼容（{mode}）", pairs, want, got)
        want = [str(episode.group_same_episode(list(enumerate(d)))) for d in dirs]
        got = run.tool("group", mode, text="".join("\t".join(d) + "\n" for d in dirs)).splitlines()
        run.check(f"同集分组（{mode}）", dirs, want, got)
    episode.set_title_match("auto")


# ---------------- 配置 ----------------

def plain(o):
    """Rust 版的键一律是文字，日期按文字保留；把 Python 的结果换成同样的形式再比。"""
    if isinstance(o, dict):
        return {str(k): plain(v) for k, v in o.items()}
    if isinstance(o, list):
        return [plain(v) for v in o]
    return str(o) if isinstance(o, datetime.date) else o


YAML_SAMPLES = [
    "", "# 只有注释\n", "a: yes\nb: No\nc: on\nd: 'on'\ne: y\n", "on: both\n", "true: 1\n2: 2\n~: 3\n",
    "[010, 08, 0x1F, 0b101, 1_000, +5, -0, 1:30, 190:20:30, -1:30, 0o17]",
    "[1e3, 1.0e3, 1.0e+3, .5, 5., -.inf, .INF, -1.5e-7, 1.5, 1:30.5, 1_0.5, +.5, 1.e+5]",
    "[~, null, Null, NULL, nUll, '', \"\"]", "[2026-01-01, 12:30:45, 1.2.3, 0.0.0.0]",
    "a: 'it''s'\nb: \"x\\ty\\u4e2d\"\nc: plain # 注释\nd: a#b\n", "a: |\n  x\n  y\nb: >-\n  p\n  q\n",
    "a: &k {x: 1}\nb: *k\nc:\n  <<: *k\n  y: 2\nd:\n  <<: [*k, {x: 9, z: 3}]\n", "a: 1\na: 2\n",
    "- a\n-\n  - b\n- {c: d, e: [f, g]}\n", "a:\n- 1\n- 2\n", "x: !!str 123\ny: !!int '7'\nz: !!float '1.5'\n",
    "a: [1, 2\n", "a: b: c\n", "a:\n\tb: 1\n", "a: 1\n b: 2\n", "a: 1\n---\nb: 2\n", "a: *nope\n",
    "a: !!python/name:os.system ''\n", "a: @x\n", "a: `x`\n", "a: %x\n", "'a", "{a: 1, b}", "? a\n: b\n",
    "a: \"UID=1_A1_2; CID=abc; SEID=d; KID=e\"\n", "path: C:\\x\\y\n", "a: http://x:80/y?z=1&w=2\n",
    "? [a, b]\n: 1\n", "﻿a: 1\n", "a: 1\r\nb: 2\r\n", "a: 123456789012345678\n",
]

CONFIGS = [
    "", "[]", "abc", "5", "scan: []\n", "scan:\n", "paths:\n  source: ''\n", "http: x\n", "a: [\n",
    "notify:\n  on: both\n", "notify:\n  'on': uploaded\n  true: both\n", "notify:\n  on: maybe\n",
    "scan:\n  interval_seconds: 0\n  stable_rounds: 0\n  min_size_mb: -1\nupload:\n  concurrency: 0\n",
    "scan:\n  interval_seconds: 1\n  stable_rounds: 99\n", "scan:\n  interval_seconds: abc\n  stable_rounds: 1.5\n",
    "scan:\n  interval_seconds: .inf\n  stable_rounds: '3'\n  min_size_mb: '1_0.5'\n",
    "scan:\n  interval_seconds: [1]\n  stable_rounds: true\n", "http:\n  port: 70000\n", "http:\n  port: 08\n",
    "http:\n  enabled: maybe\n  auth: {enabled: 2, trust_forwarded_ip: 'Yes'}\n", "http:\n  auth: null\n",
    "scan:\n  include_suffixes: {a: 1}\n  exclude_dirs: [[x]]\n", "scan:\n  include_suffixes: .mkv, .mp4\n",
    "upload:\n  mode: RAPID\n  conflict_strategy: null\n  cleanup_max_delete: 0\n", "log_level: debug\n",
    "paths:\n  map:\n    - {from: a}\n    - x\n    - {from: a, to: b}\n", "paths:\n  map: abc\n",
    "state:\n  db: 5\n", "state:\n  db: [a, 'b\"c', \"it's\", 1.5, null, true]\n", "extra:\n  keep: me\n",
    "p115:\n  cookie: 'UID=1'\n", "p115:\n  cookie_from: /x\n", "p115:\n  app: \"a'b\\n\"\n",
    "retry:\n  max_hours: 1e400\n", "retry:\n  max_hours: nan\n  interval_seconds: 1.0e+20\n",
]


def check_config(run: Run, tmp: Path) -> None:
    samples = [*YAML_SAMPLES, *CONFIGS]
    want = []
    for text in samples:
        try:
            want.append(repr(plain(yaml.safe_load(text))))
        except yaml.YAMLError:
            want.append("ERROR")
    run.check("YAML 解析", samples, want, run.tool("yaml", text="\0".join(samples)).splitlines())

    example = (RUST.parent / "config" / "config.example.yaml").read_text(encoding="utf-8")
    saved = yaml.safe_dump(cfgmod.DEFAULTS, allow_unicode=True, sort_keys=False)
    envs = [{}, {"UPILOT_SOURCE": str(tmp), "P115_COOKIE": " UID=9 ", "UPILOT_TARGET_ROOT": "/t"}]
    cases = [(t, e) for t in [example, saved, *CONFIGS] for e in envs]
    path = tmp / "config.yaml"
    want, got = [], []
    defaults = copy.deepcopy(cfgmod.DEFAULTS)
    for text, env in cases:
        # load() 会把环境变量写进共用的 DEFAULTS；正式程序只加载一次，这里反复加载要还原
        cfgmod.DEFAULTS = copy.deepcopy(defaults)
        path.write_text(text, encoding="utf-8")
        cfgmod.CONFIG_PATH = path
        os.environ.update(env)
        try:
            cfg = cfgmod.load()
            want.append(repr(plain(cfg)) + "\n" + "\n".join(cfgmod.startup_warnings(cfg)))
        except cfgmod.ConfigError as exc:
            want.append(f"ERROR {exc}")
        for k in env:
            del os.environ[k]
        got.append(run.tool("config", env={**env, "UPILOT_CONFIG": str(path)}).removesuffix("\n"))
    # YAML 语法错误的细节由各自的解析库给出，只比第一行
    want, got = ([s.split("\n细节：")[0] for s in side] for side in (want, got))
    run.check("配置加载、报错和警告", cases, want, got)


# ---------------- 状态库和扫描 ----------------

def dump_schema(db: Path) -> list:
    con = sqlite3.connect(db)
    try:
        return [con.execute("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY name").fetchall(),
                con.execute("PRAGMA table_info(files)").fetchall(),
                con.execute("PRAGMA journal_mode").fetchall()]
    finally:
        con.close()


def dump_rows(db: Path) -> list:
    con = sqlite3.connect(db)
    con.row_factory = sqlite3.Row
    try:
        rows = [dict(r) for r in con.execute("SELECT * FROM files ORDER BY path")]
    finally:
        con.close()
    for r in rows:                          # 两边运行时刻不同，只比「有没有刷新」
        r["touched"] = r.pop("updated_at") > r["created_at"]
        r.pop("created_at")
    return rows


def scan(cmd: list, tmp: Path, db: Path, extra: str) -> str:
    path = tmp / "scan.yaml"
    path.write_text(f"p115: {{cookie: x}}\npaths: {{source: {tmp / 'src'}/}}\nstate: {{db: {db}}}\n{extra}",
                    encoding="utf-8")
    r = subprocess.run([*map(str, cmd), "scan-once"], capture_output=True, text=True,
                       env={**os.environ, "UPILOT_CONFIG": str(path), "TZ": "Asia/Shanghai"})
    assert r.returncode == 0, r.stdout + r.stderr
    # 去掉每行日志开头的时间
    return "\n".join(ln[24:] if ln[:2] == "20" else ln for ln in r.stdout.splitlines())


def make_tree(src: Path) -> None:
    def put(rel: str, size: int = 10):
        p = src / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(b"x" * size)

    for i in range(1300):                   # 一个目录超过一批 500 条，也会触发分批写库
        put(f"大目录/E{i:04}.mkv", i)
    for i in range(3):
        for j in range(30):
            put(f"剧{i}/Season {j}/S{j:02}E01.mp4", 100)
    for rel in ("根.mkv", "a/下载中.mkv", "a/下载中.mkv.aria2", "a/x.MKV", "a/x.nfo", "a/无后缀", "a/.隐藏.mkv",
                "a/y.mkv.part", "@eaDir/t.mkv", ".git/t.mkv", "跳过/t.mkv", "跳过不是/t.mkv", "b/跳过/t.mkv",
                "b/深/一/点/t.ts", "引号'和\"/a'b.mkv", "空 格/ .mkv", "空 格/..x.mkv"):
        put(rel)
    os.symlink(src / "根.mkv", src / "a/软链接.mkv")
    os.symlink(src / "没有", src / "a/断链.mkv")
    os.symlink(src / "剧0", src / "目录软链接")
    os.link(src / "根.mkv", src / "a/硬链接.mkv")
    rnd = random.Random(9)
    for p in src.rglob("*.mkv"):            # 各种纳秒值：mtime 要逐位相同
        if p.exists():
            os.utime(p, ns=(0, rnd.randrange(1, 2 * 10 ** 18)))


def check_scan(run: Run, tmp: Path) -> None:
    py, rs = [sys.executable, APP / "main.py"], [run.bin]
    src = tmp / "src"
    make_tree(src)
    a, b = tmp / "py" / "state.db", tmp / "rs" / "state.db"
    extra = "scan: {stable_rounds: 3, min_size_mb: 0.000005, exclude_dirs: [/跳过/, 'b\\深']}\n"

    def edit(db: Path, sql: str) -> None:
        con = sqlite3.connect(db)
        con.execute(sql)
        con.commit()
        con.close()

    def change(n: int) -> None:
        if n == 1:
            (src / "大目录/E0100.mkv").write_bytes(b"changed" * 100)
            (src / "a/新来的.mkv").write_bytes(b"n" * 50)
            shutil.rmtree(src / "剧2")
            for db in (a, b):
                edit(db, "UPDATE files SET status='已上传', ino=NULL WHERE path LIKE '%剧1%'")
                edit(db, "UPDATE files SET stable_count=999 WHERE path LIKE '%E000%'")
                edit(db, "UPDATE files SET sha1='abc', status='待重试' WHERE path LIKE '%E01%'")
        if n == 2:
            (src / "a/下载中.mkv.aria2").unlink()

    outs, rows = ([], []), ([], [])
    for n in range(5):
        change(n)
        if n == 4:                          # 最后一轮交换数据库：两版要能接着对方的库继续跑
            py, rs = rs, py
        for i, (cmd, db) in enumerate(((py, a), (rs, b))):
            outs[i].append(scan(cmd, tmp, db, extra))
            rows[i].append(dump_rows(db))
    rounds = [f"第 {n + 1} 轮" for n in range(5)]
    run.check("扫描输出和日志", rounds, *outs)
    run.check("扫描后的库内容", rounds, *rows)
    assert len(rows[0][-1]) > 1300, "样本没有真的入库，比对没有意义"
    run.check("库结构（新库）", ["db"], [dump_schema(a)], [dump_schema(b)])

    # 仓库第一版的表结构（7eb8a1a）：缺后来加的列，要能补齐且保留数据
    olds = []
    for i, cmd in enumerate((py, rs)):
        db = tmp / f"old{i}.db"
        con = sqlite3.connect(db)
        con.execute("CREATE TABLE files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime REAL NOT NULL,"
                    " sha1 TEXT, status TEXT NOT NULL DEFAULT '待处理', stable_count INTEGER NOT NULL DEFAULT 0,"
                    " retry_count INTEGER NOT NULL DEFAULT 0, first_failed_at REAL, next_retry_at REAL,"
                    " upload_id TEXT, upload_callback TEXT, upload_oss_url TEXT, upload_partsize INTEGER,"
                    " target_dir TEXT, pid INTEGER, file_id TEXT, progress REAL DEFAULT 0,"
                    " speed REAL DEFAULT 0, message TEXT, upload_mode TEXT,"
                    " created_at REAL NOT NULL, updated_at REAL NOT NULL)")
        st = (src / "根.mkv").stat()
        con.execute("INSERT INTO files(path,size,mtime,sha1,status,stable_count,created_at,updated_at)"
                    " VALUES(?,?,?,'keep','已上传',2,1,1)",
                    (f"{src}/根.mkv", st.st_size, st.st_mtime))
        con.commit()
        con.close()
        scan(cmd, tmp, db, extra)
        olds.append([dump_schema(db), dump_rows(db)])
    assert "source_deleted" in str(olds[1][0]), "没有补列"
    run.check("老库升级", ["结构", "数据"], *olds)
    assert any(r["sha1"] == "keep" and r["ino"] for r in olds[1][1]), "老记录没保住"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--release", action="store_true", help="用 release 版比对")
    ap.add_argument("--export", action="store_true", help="重新导出 rust/data/*.json 后退出")
    args = ap.parse_args()
    if args.export:
        export()
        return 0
    for k in ("P115_COOKIE", "UPILOT_SOURCE", "UPILOT_TARGET_ROOT"):
        os.environ.pop(k, None)
    run = Run("release" if args.release else "debug")
    with tempfile.TemporaryDirectory(prefix="upilot-parity-") as d:
        check_static(run)
        check_episode(run)
        check_config(run, Path(d))
        check_scan(run, Path(d))
    print("全部一致" if not run.failed else f"{run.failed} 组不一致")
    return 1 if run.failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
