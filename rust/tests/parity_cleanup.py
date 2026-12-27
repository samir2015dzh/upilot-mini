"""洗版的比对：Python 版真的会删哪些云端文件，Rust 版列出来的必须一模一样。约 20 秒。

    cd rust && cargo build --examples && python tests/parity_cleanup.py

Python 这边跑的是真实代码的**真删模式**，删除请求在本机截下来只做记录，不联网。
Rust 版目前只演练，比的是它「本该清掉」的名单、保留的那份、依据，以及不动手时的说明。
需要 requirements.txt 里的全部依赖。
"""
from __future__ import annotations

import argparse
import asyncio
import json
import logging
import random
import sqlite3
import sys
import tempfile
import time
from pathlib import Path

from parity import Run

import episode
import p115
import store as storemod
import uploader

MODES = ["auto", "auto", "ignore", "same"]
SHOWS = ["甲剧", "甲剧 第二部", "乙剧", "Alpha.Show", "Alpha", "Beta", "[字幕组] 甲剧", ""]
TAGS = ["", ".1080p", ".2160p.HDR", ".PROPER", ".REPACK", ".v2", " (1)", ".WEB-DL"]
EXTS = [".mkv", ".mkv", ".mkv", ".mp4", ".ts", ".srt"]


class Gen:
    """名字、时间、大小都从很小的范围里取，好让重复、并列和对不上经常出现。"""

    def __init__(self, seed: int):
        self.rnd = random.Random(seed)
        self.ids = 0
        self.pick()

    def pick(self) -> None:
        """换一个目录：里面最多两部剧、两集。"""
        self.shows = self.rnd.sample(SHOWS, 2)
        self.eps = ["S01E01", self.rnd.choice(["S01E01", "S01E02", "S01E01-E02", "第1集", "- 01", "花絮"])]

    def name(self) -> str:
        r = self.rnd
        return f"{r.choice(self.shows)} {r.choice(self.eps)}{r.choice(TAGS)}{r.choice(EXTS)}".strip()

    def row(self) -> dict:
        r = self.rnd
        self.ids += 1
        row = {"n": self.name(), "fid": str(10 ** 6 + self.ids), "pc": f"pc{self.ids}",
               "s": r.choice([100, 200, "300"]), "cid": "5"}
        t = 1_700_000_000 + 60 * r.randrange(4)
        kind = r.randrange(10)
        if kind < 6:
            row["te"] = t if kind < 4 else str(t)
        elif kind < 8:
            row["t"] = time.strftime("%Y-%m-%d %H:%M", time.localtime(t))
        elif kind == 8:
            row.update(te="", tp=0, tu=t)
        return row

    def record(self, row: dict, folder: str) -> dict:
        """这个云端文件对应的本地记录，有时标识对不上、大小不同或重复。"""
        r = self.rnd
        return {"path": f"/src/{folder}/{r.randrange(10 ** 9)}/{row['n']}",
                "size": int(row["s"]) if r.random() < 0.9 else 7,
                "mtime": 1_600_000_000.5 + 60 * r.randrange(3), "created_at": 1_650_000_000.25 + r.randrange(3),
                "file_id": row["pc"] if r.random() < 0.8 else r.choice(["", "0", "None", "pc1"])}

    def rows(self) -> tuple[list[dict], list[dict]]:
        self.pick()
        rows = [self.row() for _ in range(self.rnd.randrange(7))]
        known = self.rnd.choice([0, 0.8, 1])
        return rows, [self.record(w, "a") for w in rows if self.rnd.random() < known]


class Cloud(p115.P115):
    """真实的 P115，只把网络那一层换成 `tree`。"""

    def __init__(self, tree: dict, store=None):
        self.tree, self.store = tree, store
        self.gone: list[str] = []
        self.client = self
        self._cid_mem = {}

    async def fs_files(self, payload, async_=True):
        rows = self.tree.get(str(payload["cid"]))
        if rows is None:
            return {"state": False, "errno": 20001, "error": "参数错误"}
        return {"state": True, "count": len(rows), "data": rows}

    async def delete_file(self, file_id) -> bool:
        self.gone.append(str(file_id))
        return True


def make_uploader(mgr, records=None, **cfg) -> uploader.Uploader:
    up = uploader.Uploader.__new__(uploader.Uploader)
    up.mgr, up.cleanup_prev, up.cleanup_dry = mgr, True, False
    up.cfg = {"paths": {"target_root": cfg.get("root", "/")}}
    up.cleanup_max, up.store = cfg.get("max", 3), cfg.get("store")
    return up


def show(kept: str, removed: list[str], basis: str) -> str:
    return f"{kept} ← {' + '.join(removed)} | {basis}"


def after_upload(case: dict) -> str:
    episode.set_title_match(case["mode"])
    cloud = Cloud({"5": case["rows"]})
    lookup = make_uploader(cloud)._local_lookup(case["records"])
    r = asyncio.run(cloud.cleanup_episode_newest(5, case["name"], case["max"], keep_fid=case["uploaded"],
                                                 local_lookup=lookup))
    names = {w["fid"]: w["n"] for w in case["rows"]}
    assert [names[f] for f in cloud.gone] == r["deleted"]
    return show(r["kept"], r["deleted"], r["basis"]) if r["deleted"] else r["note"]


def sweep(case: dict) -> tuple[str, list]:
    episode.set_title_match(case["mode"])
    st = storemod.Store(case["db"])
    up = make_uploader(Cloud(case["tree"], st), root=case["root"], max=case["max"], store=st)
    r = asyncio.run(up.sweep_cloud_episode_duplicates(full=case["since"] is None, since=case["since"]))
    out = take_replacements(st.db)
    st.db.close()
    return str(r["dirs"]), out


def take_replacements(db) -> list:
    """取走洗版记录。"""
    rows = [tuple(r) for r in db.execute("SELECT dir, kept, removed, basis FROM replacements ORDER BY id")]
    db.execute("DELETE FROM replacements")
    db.commit()
    return rows


def check_after_upload(run: Run, n: int) -> None:
    gen, cases = Gen(1), []
    for _ in range(n):
        rows, records = gen.rows()
        mine = gen.rnd.choice(rows) if rows and gen.rnd.random() < 0.9 else gen.row()
        cases.append({"rows": rows, "records": records, "name": mine["n"], "max": gen.rnd.choice([0, 1, 2, 3]),
                      "uploaded": gen.rnd.choice([mine["pc"], mine["pc"], mine["fid"], "", "None"]),
                      "mode": gen.rnd.choice(MODES)})
    want = [after_upload(c) for c in cases]
    count = sum(" ← " in w for w in want)
    kinds = {w.rsplit("| ", 1)[1] for w in want if " ← " in w}
    assert count > n / 10 and len(kinds) == 3, f"样本里要删的太少，比对没有意义：{count}，{kinds}"
    run.check(f"传完之后清哪些（其中 {count} 个要删）", cases, want, lines(run, "after", cases))


def check_sweep(run: Run, n: int, tmp: Path) -> None:
    gen, cases, seeds = Gen(2), [], []
    r = gen.rnd
    for i in range(n):
        dirs = [str(100 + k) for k in range(r.randrange(1, 9))]
        tree, records = {}, []
        for k, d in enumerate(dirs):
            rows, recs = gen.rows()
            # 子目录：随便指向后面的目录（最多会有 7 层深），偶尔指回自己或上层
            for sub in r.sample(dirs, r.randrange(min(3, len(dirs)) + 1)):
                if int(sub) > int(d) or r.random() < 0.1:
                    rows.insert(r.randrange(len(rows) + 1), {"cid": sub, "n": f"目录{sub}", "te": 1})
            tree[d] = rows if r.random() < 0.95 else None
            for rec in recs:
                records.append({**rec, "target_dir": f"/T/{k}", "updated_at": float(r.randrange(100)),
                                "status": r.choice(["已上传", "已上传", "已上传", "待重试"])})
        cached = {f"/T/{k}": d for k, d in enumerate(dirs) if r.random() < 0.8}
        if r.random() < 0.7:
            cached["/T"] = dirs[0]
        case = {"db": str(tmp / f"{i}.db"), "root": r.choice(["/T", " /T ", "", "/别处"]), "tree": tree,
                "max": r.choice([1, 3, 3]), "mode": r.choice(MODES), "since": r.choice([None, None, 30, 60.5])}
        seed(case["db"], records, cached)
        cases.append(case)
        seeds.append((records, cached))
    want = [sweep(c) for c in cases]
    dirs = lines(run, "sweep", cases)
    got = []
    for c, d in zip(cases, dirs, strict=True):
        con = sqlite3.connect(c["db"])
        assert all(x for (x,) in con.execute("SELECT dry FROM replacements")), "Rust 版应当全是演练"
        got.append((d, take_replacements(con)))
        con.close()
    count = sum(len(w[1]) for w in want)
    assert count > n / 2, f"样本里要删的太少，比对没有意义：{count}"
    run.check(f"巡检整棵目录树（其中 {count} 组要删）", list(zip(cases, seeds, strict=True)), want, got)


def seed(db: str, records: list[dict], cached: dict) -> None:
    st = storemod.Store(db)
    st.db.execute("PRAGMA synchronous=OFF")
    for rec in records:
        st.db.execute(f"INSERT INTO files({', '.join(rec)}) VALUES({', '.join('?' * len(rec))})", [*rec.values()])
    st.db.executemany("INSERT INTO meta VALUES(?,?)", [(f"cid:{k}", v) for k, v in cached.items()])
    st.db.commit()
    st.db.close()


def lines(run: Run, cmd: str, cases: list[dict]) -> list[str]:
    text = "".join(json.dumps(c, ensure_ascii=False) + "\n" for c in cases)
    return run.tool(cmd, text=text).removesuffix("\n").split("\n")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--release", action="store_true", help="用 release 版比对")
    args = ap.parse_args()
    logging.disable(logging.CRITICAL)
    run = Run("release" if args.release else "debug")
    check_after_upload(run, 20_000)
    with tempfile.TemporaryDirectory(prefix="upilot-parity-") as d:
        check_sweep(run, 1000, Path(d))
    print("全部一致" if not run.failed else f"{run.failed} 组不一致")
    return 1 if run.failed else 0


if __name__ == "__main__":
    sys.exit(main())
