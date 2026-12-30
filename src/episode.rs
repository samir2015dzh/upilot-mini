//! 从文件名里认「第几季第几集」，给洗版（同集只留最新一份）用。
//! 扩展名不参与：同一集的 mkv / mp4 就是同一集。
//!
//! 洗版会删云端文件，所以认不准时一律返回 None（不参与清理）。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use fancy_regex::Regex;

type Captures<'t> = fancy_regex::Captures<'t, str>;

pub const VIDEO_SUFFIXES: [&str; 16] = [
    ".mkv", ".mp4", ".ts", ".m2ts", ".mts", ".avi", ".mov", ".wmv", ".flv", ".rmvb", ".iso",
    ".vob", ".mpg", ".mpeg", ".divx", ".webm",
];

/// 剧名怎么比（配置 `upload.cleanup_title_match`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TitleMatch {
    /// 季集号相同且剧名兼容（有共同词，或一方没有剧名）
    #[default]
    Auto,
    /// 只看季集号
    Ignore,
    /// 剧名归一化后完全一样
    Same,
}

impl TitleMatch {
    /// 写错或没写都按最稳妥的 auto。
    pub fn parse(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "ignore" => Self::Ignore,
            "same" => Self::Same,
            _ => Self::Auto,
        }
    }
}

macro_rules! re {
    ($($name:ident = $pat:expr;)*) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());)*
    };
}

// 中文数字的字符集在两条规则里都要用
macro_rules! num {
    () => {
        r"(\d{1,4}|[零〇一二两三四五六七八九十百千]{1,7})"
    };
}

re! {
    // S01E02 / S01E02-E03 / S01E02E03 / S01E02-03
    SXXEYY = r"(?<![a-z0-9])s(\d{1,2})[\s.\-_]*e(\d{1,4})(?:\s*(?:-|~|–)\s*e?(\d{1,4})(?![\dpik])|e(\d{1,4})(?![\dpik]))?";
    SEASON_EPISODE = r"(?<![a-z0-9])season\s*(\d{1,2})\W{0,3}episode\s*(\d{1,4})";
    // 1x02（排除 1920x1080 / x264）
    NXNN = r"(?<![a-z0-9])(\d{1,2})x(\d{2,3})(?![a-z0-9])";
    CN_SEASON = concat!(r"第\s*", num!(), r"\s*季");
    CN_EP = concat!(r"第\s*", num!(), r"\s*[集话話期]");
    EP_ONLY = r"(?<![a-z0-9])e(?:p|pisode)?\s*(\d{1,4})(?:\s*(?:-|~|–)\s*e(?:p|pisode)?\s*(\d{1,4})(?![\dpik]))?";
    SPECIAL = r"(?<![a-z0-9])(?:sp|special)\s*(\d{1,3})(?![a-z0-9])";
    SEASON_ONLY = r"(?<![a-z0-9])(?:s|season\s*)(\d{1,2})(?![a-z0-9])";
    // 「Show - 05」「Show - 05v2」（只认 2~3 位，避开年份）
    ANIME = r"\s-\s(\d{2,3})(?:v\d)?(?=\s|$)";
    YEAR = r"(?<!\d)(?:19|20)\d{2}(?!\d)";
    TOKEN_CJK = r"[\u{3040}-\u{30ff}\u{3400}-\u{9fff}]+";
    TOKEN_LATIN = r"[a-z0-9]+";
    VER_TAG = r"(?<![a-z0-9])(proper|repack|rerip|real)(?![a-z0-9])";
    VER_NUM = r"(?<![a-z])v(\d{1,2})(?![a-z0-9])";
    BRACKETS = r"\[[^\]]*\]|【[^】]*】";
    DOTS = r"[._]+";
    // Python 的 \s 比 Rust 多这四个控制字符
    SPACES = r"[\s\x1c-\x1f]+";
    PARENS = r"\([^)]*\)|（[^）]*）";
    SEASON_WORD = r"(?<![a-z0-9])(?:s\d{1,2}|season\s*\d{1,2})(?![a-z0-9])";
    // 同一集的上下部分、正片以外的东西：「第1期（上）」「S01E01 part 2」「S01E05b」「第3期 加更」「- 12.5」
    PART = concat!(
        r"[（(\[【]\s*([上中下])\s*[）)\]】]|([上中下])[集篇半]|[集话話期]\s*([上中下])(?![\u{3400}-\u{9fff}])|",
        r"([上中下])$|(?<![a-z])((?:part|pt|cd|disc|disk)[\s._\-]*\d{1,2})(?![a-z0-9])|",
        r"(?<![a-z0-9])s\d{1,2}[\s._\-]*e\d{1,4}([a-d])(?![a-z0-9])|(?<![\d.])(\d{1,3}\.5)(?![\d.])|",
        r"(加更|纯享|彩蛋|花絮|先导|番外|预告|幕后|未播|特辑|特别|衍生|抢先)|",
        r"(?<![a-z])(sample|trailer|teaser|preview|featurette|ncop|nced)(?![a-z])",
    );
    TAIL_PUNCT = r"[\s\-–:：,，]+$";
}

const STOP: [&str; 7] = ["the", "a", "an", "of", "and", "season", "complete"];

/// 正则执行出错（回溯超限）按没匹配处理：宁可认不出，也不能认错。
fn find<'t>(re: &Regex, text: &'t str) -> Option<Captures<'t>> {
    re.captures(text).ok().flatten()
}

fn group_num(c: &Captures, i: usize) -> Option<u32> {
    digits(c.get(i)?.as_str())
}

/// `\d` 会匹配各种文字的数字；这里认半角和全角，其他的（如阿拉伯-印度数字）按认不出处理。
fn digits(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    s.chars().try_fold(0u32, |n, c| {
        let d = match c {
            '0'..='9' => c as u32 - '0' as u32,
            '０'..='９' => c as u32 - '０' as u32,
            _ => return None,
        };
        n.checked_mul(10)?.checked_add(d)
    })
}

/// 中文数字转整数：十二→12、二十→20、一百零五→105。纯数字原样返回。
fn cn_to_int(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Some(n) = digits(s) {
        return Some(n);
    }
    let (mut total, mut cur) = (0u32, 0u32);
    for c in s.chars() {
        let unit = match c {
            '千' => 1000,
            '百' => 100,
            '十' => 10,
            _ => {
                cur = "零一二三四五六七八九"
                    .chars()
                    .position(|d| d == c)
                    .or(match c {
                        '〇' => Some(0),
                        '两' => Some(2),
                        _ => None,
                    })? as u32;
                continue;
            }
        };
        total += cur.max(1) * unit;
        cur = 0;
    }
    (!s.is_empty()).then_some(total + cur)
}

/// 同 Python 的 `os.path.splitext`：开头的点不算扩展名分隔符。
pub fn splitext(name: &str) -> (&str, &str) {
    let base = name.rfind('/').map_or(0, |i| i + 1);
    match name[base..].rfind('.') {
        Some(dot) if name[base..base + dot].bytes().any(|b| b != b'.') => name.split_at(base + dot),
        _ => (name, ""),
    }
}

fn normalize(stem: &str) -> String {
    let t = BRACKETS.replace_all(stem, " "); // 剥掉 [tmdbid=…] / [字幕组]
    let t = DOTS.replace_all(&t, " ");
    SPACES.replace_all(&t, " ").trim().to_lowercase()
}

fn clean_title(text: &str) -> String {
    let mut t = text.to_string();
    for re in [&PARENS, &CN_SEASON, &SEASON_WORD, &VER_TAG, &VER_NUM] {
        t = re.replace_all(&t, " ").into_owned();
    }
    let t = TAIL_PUNCT.replace(&t, "");
    SPACES
        .replace_all(&t, " ")
        .trim_matches([' ', '-', '–', ':', '：'])
        .to_string()
}

/// 文件名里的修订标记：没有=0，v2=2，v3=3；PROPER/REPACK/RERIP/REAL 至少为 2。
/// 只在下载时间并列时用来判断谁更新。
pub fn version_score(name: &str) -> u32 {
    let text = normalize(splitext(name).0);
    let n = find(&VER_NUM, &text)
        .and_then(|c| group_num(&c, 1))
        .unwrap_or(0);
    if find(&VER_TAG, &text).is_some() {
        n.max(2)
    } else {
        n
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Episode {
    /// 归一化剧名，可能为空
    pub title: String,
    pub season: Option<u32>,
    /// 一般只有 1 个；S01E01-E02 是 [1, 2]
    pub episodes: Vec<u32>,
    /// 上下部分、加更、预告这类标记，正片是空的。不同的不能互相顶替
    pub part: String,
}

impl Episode {
    /// 季集键，不含剧名和扩展名：s01e001 / s01e001-e002 / e005（没有季号）/ e001（上）。
    pub fn key(&self) -> String {
        let eps: Vec<_> = self.episodes.iter().map(|e| format!("e{e:03}")).collect();
        let season = self.season.map(|s| format!("s{s:02}")).unwrap_or_default();
        let part = match self.part.as_str() {
            "" => String::new(),
            p => format!("（{p}）"),
        };
        format!("{season}{}{part}", eps.join("-"))
    }

    pub fn tokens(&self) -> BTreeSet<String> {
        let t = &*YEAR.replace_all(&self.title, " ");
        let latin = TOKEN_LATIN.find_iter(t).flatten();
        let cjk = TOKEN_CJK.find_iter(t).flatten();
        latin
            .chain(cjk)
            .map(|m| m.as_str().to_string())
            .filter(|w| !STOP.contains(&w.as_str()))
            .collect()
    }
}

/// `E01-E02` 这类区间：第二个数不合理（更小，或跨度 ≥100）就只认第一个。
fn range(a: u32, b: Option<u32>) -> Vec<u32> {
    match b {
        Some(b) if a < b && b < a + 100 => vec![a, b],
        _ => vec![a],
    }
}

/// 认不出季集信息、或不是视频文件就返回 None。
pub fn parse_episode(name: &str) -> Option<Episode> {
    let (stem, ext) = splitext(name);
    if !VIDEO_SUFFIXES.contains(&ext.to_lowercase().as_str()) {
        return None;
    }
    let text = normalize(stem);
    let (season, episodes, start) = locate(&text)?;
    if episodes.contains(&0) {
        return None;
    }
    let stem = stem.to_lowercase();
    let parts = PART.captures_iter(&stem).flatten();
    let parts = parts.filter_map(|c| c.iter().skip(1).flatten().next());
    let parts = parts.map(|m| m.as_str().replace([' ', '.', '_', '-'], ""));
    let parts: BTreeSet<_> = parts.collect();
    Some(Episode {
        part: parts.into_iter().collect::<Vec<_>>().join("、"),
        title: clean_title(&text[..start]),
        season,
        episodes,
    })
}

/// 依次试各种写法，返回 (季, 集, 剧名在哪里结束)。
fn locate(text: &str) -> Option<(Option<u32>, Vec<u32>, usize)> {
    let start = |c: &Captures| c.get(0).map_or(0, |m| m.start());

    if let Some(c) = find(&SXXEYY, text) {
        let end = c.get(3).or_else(|| c.get(4)).map(|m| m.as_str());
        let end = match end {
            Some(s) => Some(digits(s)?),
            None => None,
        };
        return Some((
            Some(group_num(&c, 1)?),
            range(group_num(&c, 2)?, end),
            start(&c),
        ));
    }
    for re in [&SEASON_EPISODE, &NXNN] {
        if let Some(c) = find(re, text) {
            return Some((Some(group_num(&c, 1)?), vec![group_num(&c, 2)?], start(&c)));
        }
    }
    if let Some(c) = find(&CN_EP, text)
        && let Some(n) = c.get(1).and_then(|m| cn_to_int(m.as_str()))
    {
        let season =
            find(&CN_SEASON, text).and_then(|s| Some((cn_to_int(s.get(1)?.as_str())?, start(&s))));
        let at = season.map_or(start(&c), |(_, p)| p.min(start(&c)));
        return Some((season.map(|(n, _)| n), vec![n], at));
    }
    if let Some(c) = find(&EP_ONLY, text) {
        let end = match c.get(2) {
            Some(m) => Some(digits(m.as_str())?),
            None => None,
        };
        let eps = range(group_num(&c, 1)?, end);
        return Some(match find(&SEASON_ONLY, text) {
            Some(s) => (Some(group_num(&s, 1)?), eps, start(&s).min(start(&c))),
            None => (None, eps, start(&c)),
        });
    }
    if let Some(c) = find(&ANIME, text) {
        return Some((None, vec![group_num(&c, 1)?], start(&c)));
    }
    let c = find(&SPECIAL, text)?; // SP01 → 特别篇，记成第 0 季
    Some((Some(0), vec![group_num(&c, 1)?], start(&c)))
}

pub fn episode_key(name: &str) -> Option<String> {
    parse_episode(name).map(|e| e.key())
}

/// 两个剧名（拆成词）算不算同一部剧。
fn compatible(a: &BTreeSet<String>, b: &BTreeSet<String>, mode: TitleMatch) -> bool {
    let cjk = |t: &&String| !t.is_ascii(); // 词只可能是纯 a-z0-9 或纯中日文
    let inside = |x: &String, y: &String| x.contains(y.as_str()) || y.contains(x.as_str());
    match mode {
        TitleMatch::Ignore => true,
        TitleMatch::Same => a == b,
        // 一方没带剧名（如 S01E01.mkv）：没法说不是，先算是
        TitleMatch::Auto if a.is_empty() || b.is_empty() => true,
        TitleMatch::Auto => {
            !a.is_disjoint(b)
                || a.iter()
                    .filter(cjk)
                    .any(|x| b.iter().filter(cjk).any(|y| inside(x, y)))
        }
    }
}

/// 季集相同的几份里，哪些是同一部剧。返回每部剧的下标。
///
/// 甲像乙、乙像丙，甲却不像丙，说明有一份分不清是哪部剧的，这几份就各算各的，谁也不删。
/// 没带剧名的，只有在这一集里只有一部剧时才算它的。
pub fn split_by_show(eps: &[Episode], mode: TitleMatch) -> Vec<Vec<usize>> {
    let titles: Vec<_> = eps.iter().map(Episode::tokens).collect();
    let alike = |i: usize, j: usize| compatible(&titles[i], &titles[j], mode);
    let (named, bare): (Vec<_>, Vec<_>) =
        (0..eps.len()).partition(|i| mode != TitleMatch::Auto || !titles[*i].is_empty());
    let mut shows: Vec<Vec<usize>> = Vec::new();
    for i in named {
        let (mut joined, apart): (Vec<_>, Vec<_>) = shows
            .into_iter()
            .partition(|s| s.iter().any(|j| alike(i, *j)));
        joined.push(vec![i]);
        shows = apart;
        shows.push(joined.concat());
    }
    let sure = |s: &Vec<usize>| s.iter().all(|i| s.iter().all(|j| alike(*i, *j)));
    let single = |s: Vec<usize>| s.into_iter().map(|i| vec![i]).collect();
    let split = |s| if sure(&s) { vec![s] } else { single(s) };
    let mut shows: Vec<_> = shows.into_iter().flat_map(split).collect();
    match &mut shows[..] {
        [] => shows.push(bare),
        [only] => only.extend(bare),
        _ => shows.extend(single(bare)),
    }
    shows.iter_mut().for_each(|s| s.sort_unstable());
    shows
}

/// 把文件名按「同一集」分组，返回各组成员的下标，只含成员数 ≥ 2 的组。
pub fn group_same_episode<S: AsRef<str>>(names: &[S], mode: TitleMatch) -> Vec<Vec<usize>> {
    let mut by_key: BTreeMap<String, (Vec<usize>, Vec<Episode>)> = BTreeMap::new();
    for (i, name) in names.iter().enumerate() {
        if let Some(ep) = parse_episode(name.as_ref()) {
            let same = by_key.entry(ep.key()).or_default();
            same.0.push(i);
            same.1.push(ep);
        }
    }
    let shows = by_key.values().flat_map(|(at, eps)| {
        let shows = split_by_show(eps, mode)
            .into_iter()
            .filter(|s| s.len() >= 2);
        shows.map(|s| s.into_iter().map(|i| at[i]).collect())
    });
    let mut out: Vec<Vec<usize>> = shows.collect();
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        for (name, want) in [
            ("Show.Name.S01E02.1080p.WEB-DL.mkv", Some("s01e002")),
            ("Show Name 1x02.mp4", Some("s01e002")),
            ("[字幕组] 某剧 - 05 [1080p].mp4", Some("e005")),
            ("某剧 第二季 第十二集.mkv", Some("s02e012")),
            ("Show.S01E01-E02.mkv", Some("s01e001-e002")),
            ("Show S01E01-1080p.mkv", Some("s01e001")),
            ("Show SP01.mkv", Some("s00e001")),
            ("某剧 第一百零五集.ts", Some("e105")),
            ("Movie 1920x1080 x264.mkv", None),
            ("Show S01E00.mkv", None),
            ("Show.S01E02.srt", None),
        ] {
            assert_eq!(episode_key(name).as_deref(), want, "{name}");
        }
    }

    #[test]
    fn different_shows_are_not_grouped() {
        let names = [
            "甲剧 S01E01.mkv",
            "乙剧 S01E01.mkv",
            "甲剧 S01E01 1080p.mp4",
            "甲剧 S01E02.mkv",
        ];
        assert_eq!(group_same_episode(&names, TitleMatch::Auto), [vec![0, 2]]);
        assert_eq!(
            group_same_episode(&names, TitleMatch::Ignore),
            [vec![0, 1, 2]]
        );
        // 没带剧名的那份可能是甲剧也可能是乙剧，不能靠它把两部剧连到一起
        let group = |names: &[&str]| group_same_episode(names, TitleMatch::Auto);
        assert!(group(&["甲剧 S01E01.mkv", "S01E01.mkv", "乙剧 S01E01.mkv"]).is_empty());
        let names = [
            "甲剧 S01E01.mkv",
            "S01E01.mkv",
            "乙剧 S01E01.mkv",
            "甲剧 S01E01.ts",
        ];
        assert_eq!(group(&names), [vec![0, 3]]);
        assert!(
            group(&[
                "Love Story S01E01.mkv",
                "Story Land S01E01.mkv",
                "Land Rover S01E01.mkv"
            ])
            .is_empty()
        );
        assert_eq!(group(&["甲剧 S01E01.mkv", "S01E01.mkv"]), [vec![0, 1]]);
    }

    #[test]
    fn parts_and_extras_are_not_the_same_episode() {
        let main = ["综艺 第1期.mkv", "综艺 S01E05.mkv", "番 - 12.mkv"];
        for (name, i) in [
            ("综艺 第1期（上）.mkv", 0),
            ("综艺 第1期下.mkv", 0),
            ("综艺 第1期 嘉宾来了 上.mkv", 0),
            ("综艺 第1期 加更版.mkv", 0),
            ("综艺 第1期 [纯享].mkv", 0),
            ("综艺 第1期 上半.mkv", 0),
            ("综艺 S01E05 Part 2.mkv", 1),
            ("综艺.S01E05.pt1.mkv", 1),
            ("综艺 S01E05b.mkv", 1),
            ("综艺.S01E05.sample.mkv", 1),
            ("番 - 12.5.mkv", 2),
        ] {
            assert_ne!(episode_key(name), episode_key(main[i]), "{name}");
        }
        for (name, i) in [
            ("综艺 第1期 上海站 1080p.mkv", 0),
            ("综艺 S01E05 DDP5.1 H.265.mkv", 1),
            ("番 - 12 [1080p].mkv", 2),
        ] {
            assert_eq!(episode_key(name), episode_key(main[i]), "{name}");
        }
        assert_eq!(
            episode_key("综艺 第1期（上）4K.mkv"),
            episode_key("综艺 第1期 上.mkv")
        );
    }

    #[test]
    fn version_marks() {
        assert_eq!(version_score("Show S01E01 v3.mkv"), 3);
        assert_eq!(version_score("Show.S01E01.PROPER.mkv"), 2);
        assert_eq!(version_score("Show S01E01.mkv"), 0);
    }
}
