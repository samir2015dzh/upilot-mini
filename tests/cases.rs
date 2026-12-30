//! 对答案：`cases.txt` 每行是「命令、输入、⇒、应有的结果」，用 Tab 隔开。
//!
//! 答案最初由 0.2 的 Python 版和 p115 官方库给出。改了规则就用 `UPDATE_CASES=1 cargo test --test cases`
//! 重写，再逐行看差异；这里管着「删哪个文件」，不要没看就提交。每周的上游检查用 `CASES` 换成自己的一份。

use upilot_mini::cipher::{UploadInit, decrypt, hex};
use upilot_mini::cleanup::{Entry, LocalTimes, Plan, after_upload, duplicates};
use upilot_mini::cloud::upload_target;
use upilot_mini::config::{UploadSettings, find_cookie};
use upilot_mini::episode::{TitleMatch, group_same_episode, parse_episode, version_score};
use upilot_mini::error::{Error, check, rate_limited};
use upilot_mini::store::Uploaded;
use upilot_mini::uploader::wait_text;
use upilot_mini::value::{Dig, Value};

fn plan(r: Result<Plan, String>) -> String {
    let id = |e: &Entry| format!("{}#{}", e.name, e.fid.as_deref().unwrap_or_default());
    r.map_or_else(
        |note| note,
        |p| {
            let removed: Vec<_> = p.removed.iter().map(id).collect();
            format!("{} ← {} | {}", p.kept, removed.join(" + "), p.basis)
        },
    )
}

/// 洗版的判断：`after` 是传完一个文件之后，`dups` 是巡检一个目录。
fn cleanup(cmd: &str, v: &Value) -> String {
    let num = |v: &Value, k: &str| v.dig(k).and_then(Dig::num).unwrap_or(0.0);
    let records = v.items("records").iter().map(|r| Uploaded {
        path: r.text("path"),
        size: num(r, "size") as i64,
        mtime: num(r, "mtime"),
        created_at: num(r, "created_at"),
        file_id: r.text("file_id"),
    });
    let records: Vec<_> = records.collect();
    let entries: Vec<_> = v.items("rows").iter().map(Entry::new).collect();
    let (max, mode) = (num(v, "max") as i64, TitleMatch::parse(&v.text("mode")));
    let local = || LocalTimes::new(&records);
    if cmd == "dups" {
        let all = duplicates(&entries, max, mode, local).into_iter();
        let all = all.map(|(key, n, r)| format!("{key} {n} {}", plan(r)));
        return all.collect::<Vec<_>>().join(" ; ");
    }
    let files: Vec<_> = entries.into_iter().filter(|e| e.fid.is_some()).collect();
    after_upload(
        &files,
        &v.text("name"),
        &v.text("uploaded"),
        max,
        mode,
        local,
    )
    .transpose()
    .map_or("没有旧版本".into(), plan)
}

fn seal(v: &Value) -> String {
    let init = UploadInit {
        user_id: v.text("userid"),
        user_key: v.text("userkey"),
        app_version: v.text("appversion"),
        file_name: v.text("filename"),
        file_id: v.text("fileid"),
        file_size: v.dig("filesize").and_then(Dig::int).unwrap() as u64,
        target: v.text("target"),
        sign_key: v.text("sign_key"),
        sign_val: v.text("sign_val"),
    };
    let (token, body) = init.seal(v.dig("t").and_then(Dig::int).unwrap() as u32);
    format!("{token} {}", hex(body))
}

fn unhex(s: &str) -> Vec<u8> {
    let bytes = (0..s.len()).step_by(2);
    bytes
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// 这个应答要怎么处理。
fn classify(resp: Value) -> String {
    let kinds = |e: &Error| {
        [
            ("登录失效", e.is_auth()),
            ("限流", e.is_rate_limited()),
            ("忙", e.is_busy()),
            ("没有目录", e.is_missing_dir()),
        ]
    };
    match check(resp) {
        Ok(v) if rate_limited(&v) => "限流".into(),
        Ok(_) => "正常".into(),
        Err(e) => {
            let hit: Vec<_> = kinds(&e).iter().filter(|k| k.1).map(|k| k.0).collect();
            if hit.is_empty() {
                "其他错误".into()
            } else {
                hit.join("、")
            }
        }
    }
}

fn answer(cmd: &str, input: &str) -> String {
    let (cmd, mode) = cmd.split_once(' ').unwrap_or((cmd, ""));
    let names: Vec<&str> = input.split('\t').collect();
    let v: Value = serde_json::from_str(input).unwrap_or_default();
    match cmd {
        "episode" => parse_episode(input).map_or("认不出".into(), |e| {
            format!(
                "{} {:?} {:?} v{}",
                e.key(),
                e.title,
                e.tokens(),
                version_score(input)
            )
        }),
        "group" => format!("{:?}", group_same_episode(&names, TitleMatch::parse(mode))),
        "after" | "dups" => cleanup(cmd, &v),
        "seal" => seal(&v),
        "decrypt" => decrypt(&unhex(input)).map_or("ERROR".into(), hex),
        "check" => classify(v),
        "target" => {
            let map = v
                .items("map")
                .iter()
                .map(|m| (m.text("from"), m.text("to")));
            let cfg = UploadSettings {
                source: v.text("source"),
                target_root: v.text("root"),
                map: map.collect(),
                ..Default::default()
            };
            upload_target(&v.text("file"), &cfg)
        }
        "wait" => wait_text(input.parse().unwrap()),
        "cookie" => find_cookie(&v.show()).unwrap_or_default(),
        _ => panic!("不认识的命令：{cmd}"),
    }
}

#[test]
fn answers_match() {
    // 云端有的时间不带时区。SAFETY：这个程序只有这一个测试，还没有别的线程
    unsafe { std::env::set_var("TZ", "UTC") };
    let own = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cases.txt");
    let path = std::env::var("CASES").unwrap_or(own.into());
    let (mut bad, mut fresh) = (Vec::new(), String::new());
    for line in std::fs::read_to_string(&path).unwrap().lines() {
        let (question, want) = line.split_once("\t⇒\t").unwrap();
        let (cmd, input) = question.split_once('\t').unwrap();
        let got = answer(cmd, input);
        if got != want {
            bad.push(format!("{question}\n  应该是 {want}\n  实际是 {got}"));
        }
        fresh += &format!("{question}\t⇒\t{got}\n");
    }
    if std::env::var_os("UPDATE_CASES").is_some() {
        return std::fs::write(&path, fresh).unwrap();
    }
    assert!(bad.is_empty(), "{} 条不对：\n{}", bad.len(), bad.join("\n"));
}
