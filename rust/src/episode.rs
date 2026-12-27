//! 从文件名里认「第几季第几集」，给洗版（同集只留最新一份）用。逐条移植 `app/episode.py`，
//! 规则来源和取舍见那边的说明。扩展名不参与：同一集的 mkv / mp4 就是同一集。
//!
//! 洗版会删云端文件，所以认不准时一律返回 None（不参与清理）。

use std::collections::{BTreeSet, HashMap};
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
}

impl Episode {
    /// 季集键，不含剧名和扩展名：s01e001 / s01e001-e002 / e005（没有季号）。
    pub fn key(&self) -> String {
        let eps: Vec<_> = self.episodes.iter().map(|e| format!("e{e:03}")).collect();
        let eps = eps.join("-");
        self.season
            .map_or_else(|| eps.clone(), |s| format!("s{s:02}{eps}"))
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
    Some(Episode {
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

pub fn titles_compatible(a: &Episode, b: &Episode, mode: TitleMatch) -> bool {
    if mode == TitleMatch::Ignore {
        return true;
    }
    let (ta, tb) = (a.tokens(), b.tokens());
    if mode == TitleMatch::Same {
        return ta == tb;
    }
    // 一方没带剧名（如 S01E01.mkv）：无法证伪，按同剧
    if ta.is_empty() || tb.is_empty() || !ta.is_disjoint(&tb) {
        return true;
    }
    let is_cjk = |t: &&String| !t.is_ascii(); // 词只可能是纯 a-z0-9 或纯中日文
    ta.iter().filter(is_cjk).any(|x| {
        tb.iter()
            .filter(is_cjk)
            .any(|y| x.contains(y.as_str()) || y.contains(x.as_str()))
    })
}

fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// 把文件名按「同一集」分组，返回各组成员的下标，只含成员数 ≥ 2 的组。
/// 先按季集键聚，再按剧名兼容性拆开：同一目录里两部剧的 S01E01 不会混成一组。
pub fn group_same_episode<S: AsRef<str>>(names: &[S], mode: TitleMatch) -> Vec<Vec<usize>> {
    let mut buckets: Vec<Vec<(usize, Episode)>> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        if let Some(ep) = parse_episode(name.as_ref()) {
            let slot = *by_key.entry(ep.key()).or_insert_with(|| {
                buckets.push(Vec::new());
                buckets.len() - 1
            });
            buckets[slot].push((i, ep));
        }
    }
    let mut out = Vec::new();
    for members in buckets.iter().filter(|m| m.len() >= 2) {
        let mut parent: Vec<usize> = (0..members.len()).collect();
        for i in 0..members.len() {
            for j in i + 1..members.len() {
                if titles_compatible(&members[i].1, &members[j].1, mode) {
                    let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                    parent[a] = b;
                }
            }
        }
        let mut clusters: Vec<(usize, Vec<usize>)> = Vec::new();
        for (i, (idx, _)) in members.iter().enumerate() {
            let r = root(&mut parent, i);
            match clusters.iter_mut().find(|(k, _)| *k == r) {
                Some((_, c)) => c.push(*idx),
                None => clusters.push((r, vec![*idx])),
            }
        }
        out.extend(
            clusters
                .into_iter()
                .map(|(_, c)| c)
                .filter(|c| c.len() >= 2),
        );
    }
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
    }

    #[test]
    fn version_marks() {
        assert_eq!(version_score("Show S01E01 v3.mkv"), 3);
        assert_eq!(version_score("Show.S01E01.PROPER.mkv"), 2);
        assert_eq!(version_score("Show S01E01.mkv"), 0);
    }
}
