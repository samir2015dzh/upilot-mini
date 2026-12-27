//! 给 `tests/parity.py` 用的小工具：从标准输入读样本，把 Rust 版的结果按行打出来。

use std::io::{BufWriter, Read, Write, stdin, stdout};

use upilot_mini::config::Config;
use upilot_mini::episode::{
    TitleMatch, group_same_episode, parse_episode, titles_compatible, version_score,
};
use upilot_mini::yaml;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map_or("", String::as_str);
    let mode = TitleMatch::parse(args.get(2).map_or("", String::as_str));
    let mut out = BufWriter::new(stdout().lock());
    if cmd == "config" {
        // 路径走 UPILOT_CONFIG，与正式程序相同
        let text = match Config::load() {
            Ok(c) => format!("{}\n{}", c.root().py_repr(), c.warnings().join("\n")),
            Err(e) => format!("ERROR {e}"),
        };
        writeln!(out, "{text}").unwrap();
        return;
    }
    let mut input = String::new();
    stdin().read_to_string(&mut input).unwrap();
    if cmd == "yaml" {
        // 样本之间用 NUL 隔开
        for doc in input.split('\0') {
            let r = yaml::parse(doc).map_or_else(|_| "ERROR".into(), |v| v.py_repr());
            writeln!(out, "{r}").unwrap();
        }
        return;
    }
    for line in input.lines() {
        let names: Vec<&str> = line.split('\t').collect();
        let r = match cmd {
            "episode" => {
                let ep = parse_episode(line);
                let (key, title, tokens) = ep.map_or_else(Default::default, |e| {
                    let tokens: Vec<String> = e.tokens().into_iter().collect();
                    (e.key(), e.title, tokens.join("|"))
                });
                format!("{key}\t{title}\t{tokens}\t{}", version_score(line))
            }
            "titles" => match (parse_episode(names[0]), parse_episode(names[1])) {
                (Some(a), Some(b)) => titles_compatible(&a, &b, mode).to_string(),
                _ => "none".into(),
            },
            "group" => format!("{:?}", group_same_episode(&names, mode)),
            other => panic!("不认识的命令：{other}"),
        };
        writeln!(out, "{r}").unwrap();
    }
}
