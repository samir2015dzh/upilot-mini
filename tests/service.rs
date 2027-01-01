//! 整个服务对着假的 115、阿里云和通知接口跑：真的扫描、加密、签名、上传、洗版、扫码登录和面板。

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant, SystemTime};

use aes::Aes128;
use base64::{Engine, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::NoPadding};
use serde_json::json;
use sha1::{Digest, Sha1};
use upilot_mini::cipher::{encrypt, hex, quote};
use upilot_mini::client::Client;
use upilot_mini::config::{Config, port_file};
use upilot_mini::control::Control;
use upilot_mini::http::{self, Request, Response, param};
use upilot_mini::store::{FileStat, ScanBatch, Store};
use upilot_mini::value::{Dig, Value};
use upilot_mini::{logging, login, service};

const COOKIE: &str = "UID=100_A1_1; CID=c; SEID=s";
const MIB: usize = 1024 * 1024;

// ---------------- 假的 115 ----------------

#[derive(Clone, Default)]
struct Call {
    host: String,
    path: String,
    query: String,
    body: Vec<u8>,
    cookie: String,
    /// 上传初始化时解出来的表单
    form: String,
}

impl Call {
    fn get(&self, key: &str) -> String {
        let from = if self.form.is_empty() {
            &self.query
        } else {
            &self.form
        };
        param(from, key)
    }
}

/// 收到的全部请求，和云端各个目录里的东西。
#[derive(Default)]
struct Cloud {
    calls: Vec<Call>,
    dirs: BTreeMap<String, Vec<Value>>,
    /// 上传编号 → 已经收到的分块
    parts: BTreeMap<String, BTreeMap<u64, Vec<u8>>>,
    /// 传完的对象 → SHA1
    objects: BTreeMap<String, String>,
}

type Net = Arc<Mutex<Cloud>>;

fn reply(code: u16, body: impl Into<Vec<u8>>) -> Option<Response> {
    Some(Response::text(code, body))
}

fn fail(code: i64, error: &str) -> Option<Response> {
    reply(
        200,
        json!({"state": false, "errno": code, "error": error}).to_string(),
    )
}

/// 上传初始化的应答是加密的：每块先写长度，再是 LZ4。
fn sealed(v: &Value) -> Option<Response> {
    let block = lz4_flex::block::compress(v.to_string().as_bytes());
    let mut raw = (block.len() as u16).to_le_bytes().to_vec();
    raw.extend(block);
    let mut body = encrypt(&raw);
    body.extend(b"twelve bytes"); // 真的 115 在密文后面还带 12 字节
    reply(200, body)
}

fn hit() -> Option<Response> {
    sealed(&json!({"status": 2, "pickcode": "pc-new"}))
}

fn miss() -> Option<Response> {
    sealed(&json!({"status": 1, "message": "没有"}))
}

/// 没命中，给出上传地址。对象名就是文件名。
fn go_upload(c: &Call) -> Option<Response> {
    let callback = json!({"callback": "{\"u\":\"中文\"}", "callback_var": "{}"});
    sealed(
        &json!({"status": 1, "bucket": "bkt", "object": hex(c.get("filename")), "callback": callback}),
    )
}

fn open_form(body: &[u8]) -> String {
    let key = b"\xfb\x1a\x19\xd6R\xf5\xaa\xf7\xbce\x1d\x0fi\xbfB/";
    let iv = b"i\xbfB/I\x96\x05P\xa0\xadD\xec4F\xcbL";
    let plain = cbc::Decryptor::<Aes128>::new(key.into(), iv.into());
    let mut body = body.to_vec();
    let plain = plain.decrypt_padded::<NoPadding>(&mut body).unwrap();
    String::from_utf8_lossy(plain)
        .trim_end_matches(char::is_control)
        .into()
}

fn standard(c: &Call, net: &mut Cloud) -> Option<Response> {
    match c.path.as_str() {
        "/files/uploadinfo" => reply(200, r#"{"state":true,"user_id":100,"userkey":"ABC"}"#),
        "/files/get_path_id" => {
            let id = 1000 + c.get("path").len();
            reply(
                200,
                json!({"state": true, "data": {"file_id": id.to_string()}}).to_string(),
            )
        }
        "/files" => {
            let Some(rows) = net.dirs.get(&c.get("cid")) else {
                return fail(20001, "参数错误");
            };
            let at: usize = c.get("offset").parse().unwrap();
            let page: Vec<_> = rows.iter().skip(at).take(1150).collect();
            reply(
                200,
                json!({"state": true, "count": rows.len(), "data": page}).to_string(),
            )
        }
        "/rb/delete" => {
            let fid = param(&String::from_utf8_lossy(&c.body), "fid");
            net.dirs
                .values_mut()
                .for_each(|d| d.retain(|r| r.text("fid") != fid));
            reply(200, r#"{"state":true}"#)
        }
        "/3.0/gettoken.php" => {
            assert_eq!(c.cookie, "", "取令牌不该带 cookie");
            let token = json!({"StatusCode": "200", "AccessKeyId": "a", "AccessKeySecret": "s",
                               "SecurityToken": "t", "Expiration": "2999-01-01T00:00:00Z"});
            reply(200, token.to_string())
        }
        _ if c.host.ends_with("aliyuncs.com") => oss(c, net),
        _ => reply(404, ""),
    }
}

fn oss(c: &Call, net: &mut Cloud) -> Option<Response> {
    assert_eq!(c.cookie, "", "115 的 cookie 发给了阿里云");
    let (key, id) = (
        c.path.trim_start_matches('/').to_string(),
        c.get("uploadId"),
    );
    if id.is_empty() {
        net.parts.insert(key.clone(), BTreeMap::new());
        return reply(200, format!("<R><UploadId>{key}</UploadId></R>"));
    }
    let Some(parts) = net.parts.get_mut(&id) else {
        return reply(404, "<Error><Code>NoSuchUpload</Code></Error>");
    };
    let etag = |b: &[u8]| format!("\"{}\"", hex(md5::Md5::digest(b)).to_uppercase());
    if let Ok(n) = c.get("partNumber").parse() {
        let etag = etag(&c.body);
        parts.insert(n, c.body.clone());
        return reply(200, "").map(|r| r.with("ETag", etag));
    }
    if c.body.is_empty() {
        let after: u64 = c.get("part-number-marker").parse().unwrap_or(0);
        let rows: Vec<_> = parts.iter().filter(|(n, _)| **n > after).collect();
        let page: String = rows.iter().take(2).map(|(n, b)| {
            let (etag, size) = (etag(b).replace('"', "&quot;"), b.len());
            format!("<Part><PartNumber>{n}</PartNumber><ETag>{etag}</ETag><Size>{size}</Size></Part>")
        }).collect();
        let last = rows.iter().take(2).next_back().map_or(0, |(n, _)| **n);
        let more = rows.len() > 2;
        return reply(
            200,
            format!(
                "<R><NextPartNumberMarker>{last}</NextPartNumberMarker>\
                                   <IsTruncated>{more}</IsTruncated>{page}</R>"
            ),
        );
    }
    let whole = parts.values().fold(Sha1::new(), |h, b| h.chain_update(b));
    net.objects.insert(key, hex(whole.finalize()));
    reply(200, r#"{"state":true,"data":{"pick_code":"pk"}}"#)
}

/// 起一个假服务器。`special` 返回 None 的请求按平常的样子答；第二个参数是这个文件第几次来问。
fn cloud(
    special: impl Fn(&Call, usize) -> Option<Response> + Send + Sync + 'static,
) -> (String, Net) {
    let net = Net::default();
    let seen = net.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    http::serve(listener, move |req: &mut Request| {
        let mut c = Call {
            host: req.header("x-orig-host").into(),
            path: req.path.clone(),
            query: req.query.clone(),
            cookie: req.header("cookie").into(),
            body: req.body().unwrap_or_default(),
            form: String::new(),
        };
        if c.path == "/4.0/initupload.php" {
            c.form = open_form(&c.body);
        }
        let mut net = seen.lock().unwrap();
        net.calls.push(c.clone());
        let same = |o: &&Call| {
            o.path == c.path
                && o.form.is_empty() == c.form.is_empty()
                && o.get("filename") == c.get("filename")
                && o.get("partNumber") == c.get("partNumber")
        };
        let nth = net.calls.iter().filter(same).count();
        drop(net);
        let special = special(&c, nth);
        special
            .or_else(|| standard(&c, &mut seen.lock().unwrap()))
            .unwrap()
    });
    (url, net)
}

fn count(net: &Net, path: &str) -> usize {
    net.lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| c.path == path)
        .count()
}

// ---------------- 起一个服务 ----------------

struct App {
    home: tempfile::TempDir,
    control: Arc<Control>,
    store: Arc<Store>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

fn write(path: PathBuf, data: &[u8], age: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    let time = SystemTime::now() - Duration::from_secs(age);
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

impl App {
    /// 目录和配置都备好，还没开始跑。`settings` 是「键: 值」，值按 YAML 写。
    fn prepare(files: &[(&str, &[u8])], settings: &[(&str, &str)]) -> Self {
        let home = tempfile::tempdir().unwrap();
        for (i, (name, data)) in files.iter().enumerate() {
            write(home.path().join("src").join(name), data, 1000 - i as u64);
        }
        let config = home.path().join("config.yaml");
        fs::write(&config, "").unwrap();
        let mut cfg = Config::load_from(&config).unwrap();
        let dir = home.path().display();
        let (src, db) = (format!("{dir}/src"), format!("{dir}/state.db"));
        for (key, value) in [
            ("p115.cookie", COOKIE),
            ("paths.source", &src),
            ("paths.target_root", "/T"),
            ("state.db", &db),
            ("scan.interval_seconds", "2"),
            ("scan.stable_rounds", "1"),
            ("upload.init_min_interval", "0"),
            ("upload.transient_retries", "0"),
            ("retry.interval_seconds", "1"),
            ("retry.max_count", "2"),
            ("http.enabled", "false"),
        ]
        .iter()
        .chain(settings)
        {
            cfg.set(key, upilot_mini::yaml::parse(value).unwrap());
        }
        let store = Arc::new(Store::open(&db).unwrap());
        Self {
            home,
            control: Arc::new(Control::new(cfg)),
            store,
            thread: None,
        }
    }

    fn start(mut self, url: &str) -> Self {
        let (control, store, url) = (self.control.clone(), self.store.clone(), url.to_string());
        self.thread = Some(thread::spawn(move || {
            service::run(control, store, false, |cookie| {
                Client::new(cookie).with_gateway(&url)
            })
        }));
        self
    }

    fn path(&self, name: &str) -> String {
        self.home
            .path()
            .join("src")
            .join(name)
            .to_string_lossy()
            .into()
    }

    fn row(&self, name: &str) -> Value {
        self.store
            .task(&self.path(name))
            .unwrap()
            .unwrap_or_default()
    }

    /// 等到 `name` 的状态是 `status`、说明里有 `text`。
    #[track_caller]
    fn expect(&self, name: &str, status: &str, text: &str) -> Value {
        wait(|| {
            let r = self.row(name);
            let ok = r["status"] == status && r.text("message").contains(text);
            if ok {
                Ok(r)
            } else {
                Err(format!("{name}：{} {}", r["status"], r["message"]))
            }
        })
    }

    fn port(&self) -> u16 {
        let file = port_file(self.control.config().path());
        wait(|| {
            fs::read_to_string(&file)
                .map_err(|e| e.to_string())?
                .parse()
                .map_err(|_| "空的".into())
        })
    }

    fn stop(&mut self) {
        self.control.stop();
        if let Some(t) = self.thread.take() {
            t.join().unwrap().unwrap();
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.control.stop();
    }
}

#[track_caller]
fn wait<T>(mut check: impl FnMut() -> Result<T, String>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match check() {
            Ok(v) => return v,
            Err(why) if Instant::now() > deadline => panic!("等不到：{why}"),
            Err(_) => sleep(Duration::from_millis(20)),
        }
    }
}

// ---------------- 秒传 ----------------

#[test]
fn every_kind_of_answer_ends_in_the_right_state() {
    let body: Vec<u8> = (0..3000).map(|i| (i % 251) as u8).collect();
    let good = hex(Sha1::digest(&body[5..=1200])).to_uppercase();
    let (url, net) = cloud(move |c, nth| match (c.get("filename").as_str(), nth) {
        _ if c.form.is_empty() => None,
        ("校验.mkv", 1) => sealed(&json!({"status": 7, "sign_key": "K", "sign_check": "5-1200"})),
        ("校验.mkv", _) if c.get("sign_val") == good && c.get("sign_key") == "K" => hit(),
        ("第二次.mkv", 1) | ("没有.mkv" | "校验.mkv", _) => miss(),
        ("忙.mkv", 1) => fail(990009, "上一个操作尚未执行完成"),
        ("目录没了.mkv", 1) => fail(10014, "目录不存在"),
        ("乱码.mkv", _) => reply(200, "<html>"),
        ("明文.mkv", _) => reply(200, r#"{"status":2,"data":{"file_id":"77"}}"#),
        _ => hit(),
    });
    let names = [
        "校验",
        "第二次",
        "没有",
        "忙",
        "目录没了",
        "乱码",
        "明文",
        "命中 #1+&?",
    ];
    let names = names.map(|n| format!("甲/{n}.mkv"));
    let files: Vec<_> = names
        .iter()
        .map(|n| (n.as_str(), body.as_slice()))
        .collect();
    let settings = [
        ("upload.delete_after_upload", "true"),
        ("upload.transient_retries", "1"),
        ("upload.cleanup_previous_versions", "false"),
        ("paths.map", "[{from: 甲, to: /动画 & 更多}]"),
        ("retry.long_interval_seconds", "1200"),
    ];
    let app = App::prepare(&files, &settings).start(&url);
    for name in ["校验", "第二次", "忙", "目录没了", "明文", "命中 #1+&?"] {
        let r = app.expect(&format!("甲/{name}.mkv"), "已上传", "命中");
        assert_eq!(r["target_dir"], "/动画 & 更多");
        wait(|| match fs::exists(r.text("path")) {
            Ok(false) => Ok(()),
            _ => Err("传完要删源文件".into()),
        });
    }
    let r = app.expect("甲/没有.mkv", "待重试", "已问 3 次");
    assert_eq!(r["retry_count"], 3, "短间隔 2 次，之后改成长间隔");
    app.expect("甲/乱码.mkv", "待重试", "115 的应答有问题");
    assert!(fs::exists(app.path("甲/没有.mkv")).unwrap());
    let net = net.lock().unwrap();
    let info = net.calls.iter().filter(|c| c.path == "/files/uploadinfo");
    assert_eq!(info.count(), 1, "userkey 只该取一次");
    assert!(
        net.calls
            .iter()
            .all(|c| c.cookie == COOKIE && c.host.ends_with(".115.com"))
    );
    let first = net
        .calls
        .iter()
        .find(|c| c.get("filename") == "明文.mkv")
        .unwrap();
    assert_eq!(
        first.get("target"),
        format!("U_1_{}", 1000 + "/动画 & 更多".len())
    );
    assert_eq!(
        first.get("fileid"),
        hex(Sha1::digest(
            (0..3000).map(|i| (i % 251) as u8).collect::<Vec<_>>()
        ))
        .to_uppercase()
    );
}

#[test]
fn trouble_with_115_never_counts_against_the_files() {
    let all =
        |r: fn() -> Option<Response>| move |c: &Call, _| (!c.form.is_empty()).then(r).flatten();
    let at = |path: &'static str| {
        move |c: &Call, _| (c.path == path).then(|| fail(99, "请重新登录")).flatten()
    };
    type Special = Box<dyn Fn(&Call, usize) -> Option<Response> + Send + Sync>;
    let cases: Vec<(&str, Special, usize)> = vec![
        ("登录失效", Box::new(all(|| fail(99, "请重新登录"))), 1),
        ("登录失效", Box::new(at("/files/get_path_id")), 0),
        ("登录失效", Box::new(at("/files/uploadinfo")), 0),
        ("限制", Box::new(all(|| fail(590075, "操作太频繁"))), 1),
        (
            "限制",
            Box::new(all(|| {
                sealed(&json!({"status": 1, "message": "已达到当前访问上限"}))
            })),
            1,
        ),
        ("限制", Box::new(all(|| reply(405, ""))), 1),
        ("连不上", Box::new(all(|| reply(502, ""))), 2),
        (
            "连不上",
            Box::new(all(|| resume_unwind(Box::new("断开")))),
            2,
        ),
    ];
    let run = |(text, special, asked): (&str, Special, usize)| {
        let (url, net) = cloud(special);
        let settings = [("upload.concurrency", "1")];
        let mut app = App::prepare(&[("a.mkv", b"1"), ("b.mkv", b"2")], &settings).start(&url);
        let r = app.expect("a.mkv", "待重试", text);
        assert!(
            r["retry_count"] == 0 && r["first_failed_at"].is_null(),
            "{r}"
        );
        sleep(Duration::from_millis(300));
        assert_eq!(
            count(&net, "/4.0/initupload.php"),
            asked,
            "{text}：断路器没拦住"
        );
        app.stop();
    };
    thread::scope(|s| cases.into_iter().for_each(|c| drop(s.spawn(|| run(c)))));
}

// ---------------- 洗版 ----------------

/// 115 的文件编号都是数字。
fn fid(name: &str) -> String {
    crc32fast::hash(name.as_bytes()).to_string()
}

fn item(name: &str, minute: i64) -> Value {
    json!({"n": name, "fid": fid(name), "te": 1_700_000_000 + 60 * minute, "s": 5, "pc": format!("p{minute}")})
}

#[test]
fn older_versions_go_to_the_trash() {
    let run =
        |dry: &str, deletes: bool| {
            let (url, net) = cloud(move |c, _| match c.path.as_str() {
                "/rb/delete" if !deletes => fail(20001, "参数错误"),
                _ if c.form.is_empty() => None,
                _ => hit(),
            });
            let dir = (1000 + "/T/剧".len()).to_string();
            // 旧版本在第二页；没带剧名的分不清是谁的；上下两期不是同一集；加更不是正片
            let mut rows: Vec<_> = (0..1200)
                .map(|i| item(&format!("说明{i}.txt"), 1))
                .collect();
            rows.extend([
                item("甲剧 S01E01.1080p.mkv", 1),
                item("甲剧 S01E01.720p.mp4", 2),
                item("甲剧 S01E02.mkv", 1),
            ]);
            rows.extend([
                item("S01E03.mkv", 1),
                item("乙剧 S01E03.mkv", 1),
                item("综艺 第4期（上）.mkv", 1),
                item("综艺 第4期 加更.mkv", 1),
            ]);
            rows.extend((0..4).map(|i| item(&format!("甲剧 S01E05.{i}.mkv"), i)));
            let new = [
                "甲剧 S01E01.2160p.mkv",
                "甲剧 S01E03.mkv",
                "综艺 第4期（下）.mkv",
                "甲剧 S01E05.v2.mkv",
            ];
            // 传上去的马上能列出来
            rows.extend(new.iter().map(
                |n| json!({"n": n, "fid": fid(n), "te": 1_800_000_000, "s": 5, "pc": "pc-new"}),
            ));
            {
                let mut net = net.lock().unwrap();
                net.dirs.insert(dir.clone(), rows);
                // 巡检要看的老目录
                net.dirs
                    .insert("2000".into(), vec![json!({"cid": "2001", "n": "S01"})]);
                net.dirs.insert(
                    "2001".into(),
                    vec![item("丁剧 S01E01.mkv", 9), item("丁剧 S01E01.HDR.mkv", 8)],
                );
            }
            let files = new.map(|n| (format!("剧/{n}"), n.as_bytes()));
            let files: Vec<_> = files.iter().map(|(n, d)| (n.as_str(), *d)).collect();
            let app = App::prepare(&files, &[("upload.cleanup_dry_run", dry)]);
            app.store.set_dir_id("/T/老剧", 2000).unwrap();
            let old = FileStat {
                path: "/gone/丁剧.mkv".into(),
                size: 5,
                mtime: 1.0,
                ino: None,
            };
            app.store
                .apply_scan(&ScanBatch {
                    new_files: vec![old],
                    ..Default::default()
                })
                .unwrap();
            app.store
                .set(
                    "/gone/丁剧.mkv",
                    &[("status", &"已上传"), ("target_dir", &"/T/老剧")],
                )
                .unwrap();
            let mut app = app.start(&url);
            for n in new {
                app.expect(&format!("剧/{n}"), "已上传", "命中");
            }
            app.expect("剧/甲剧 S01E05.v2.mkv", "已上传", "超过上限");
            let left = |id: &str| {
                net.lock().unwrap().dirs[id]
                    .iter()
                    .map(|r| r.text("n"))
                    .filter(|n| !n.contains("说明"))
                    .collect::<Vec<_>>()
            };
            if dry == "true" || !deletes {
                let text = if deletes {
                    "本该清：甲剧 S01E01.1080p.mkv、甲剧 S01E01.720p.mp4"
                } else {
                    "清掉 0 个"
                };
                app.expect(&format!("剧/{}", new[0]), "已上传", text);
                assert_eq!(left(&dir).len(), 15, "不该删任何东西");
            } else {
                app.expect(&format!("剧/{}", new[0]), "已上传", "旧版本已清 2 个");
                wait(|| {
                    if left("2001").len() == 1 {
                        Ok(())
                    } else {
                        Err("巡检没清掉旧的".into())
                    }
                });
                assert_eq!(left("2001"), ["丁剧 S01E01.mkv"]);
                let left = left(&dir);
                assert_eq!(left.len(), 13, "{left:?}");
                assert!(
                    !left
                        .iter()
                        .any(|n| n.contains("1080p") || n.contains("720p"))
                );
            }
            app.stop();
        };
    thread::scope(|s| {
        s.spawn(|| run("false", true));
        s.spawn(|| run("true", true));
        s.spawn(|| run("false", false));
    });
}

// ---------------- 生成 strm ----------------

#[test]
fn strm_follows_what_is_really_in_the_cloud() {
    let (url, net) = cloud(|c, _| (!c.form.is_empty()).then(hit)?);
    let season = (1000 + "/T/剧/S01".len()).to_string();
    let rows = [
        // 115 给新传的改了名；同名的旧版还在，另有一份更早的
        ("甲 S01E01.mkv", 1, "p1"),
        ("甲 S01E01.old.mp4", 2, "p2"),
        ("甲 S01E01(1).mkv", 9, "pc-new"),
    ];
    let rows = rows.map(|(n, t, pc)| {
        let mut row = item(n, t);
        row["pc"] = pc.into();
        row
    });
    {
        let mut net = net.lock().unwrap();
        net.dirs.insert(season, rows.into());
    }
    let out = tempfile::tempdir().unwrap();
    let dir = out.path().join("strm");
    let settings = [
        ("strm.enabled", "true"),
        ("strm.dir", dir.to_str().unwrap()),
        ("strm.url", "http://h:1"),
        ("strm.root", "/T"),
    ];
    let files: [(&str, &[u8]); 3] = [
        ("剧/S01/甲 S01E01.mkv", b"v"),
        ("剧/S01/甲 S01E01.srt", b"sub"),
        ("剧/tvshow.nfo", b"nfo"),
    ];
    let app = App::prepare(&files, &settings);
    let mut app = app.start(&url);
    // 输出目录还没挂上：不自己建，记着，挂上了自动补
    app.expect("剧/S01/甲 S01E01.mkv", "已上传", "strm 没生成");
    app.expect("剧/S01/甲 S01E01.mkv", "已上传", "旧版本已清 2 个");
    assert!(!dir.exists(), "不该自己建输出目录");
    fs::create_dir(&dir).unwrap();
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
    let there = |name: &str| {
        wait(|| match read(name) {
            text if text.is_empty() => Err(format!("没有 {name}")),
            text => Ok(text),
        })
    };
    let strm = there("剧/S01/甲 S01E01(1).strm");
    assert!(strm.ends_with("%20S01E01%281%29.mkv"), "{strm}");
    assert!(strm.starts_with("http://h:1/static/http/h:1/False/%2FT%2F"));
    assert!(!dir.join("剧/S01/甲 S01E01.strm").exists(), "旧版已经清了");
    assert_eq!(there("剧/S01/甲 S01E01.srt"), "sub");
    assert_eq!(there("剧/tvshow.nfo"), "nfo");
    assert!(app.store.pending_strm().unwrap().is_empty());
    // 字幕比视频来得晚，也要跟过去
    write(
        app.home.path().join("src/剧/S01/甲 S01E01.ass"),
        b"late",
        60,
    );
    assert_eq!(there("剧/S01/甲 S01E01.ass"), "late");
    app.stop();
}

#[test]
fn sweep_replaces_strm_in_nested_directories() {
    let (url, net) = cloud(|_, _| None);
    net.lock().unwrap().dirs.extend([
        ("2000".into(), vec![json!({"cid": "2001", "n": "S01"})]),
        (
            "2001".into(),
            vec![item("丁 S01E01.mkv", 9), item("丁 S01E01.HDR.mkv", 8)],
        ),
    ]);
    let out = tempfile::tempdir().unwrap();
    let old = out.path().join("T/老剧/S01/丁 S01E01.HDR.strm");
    let new = old.with_file_name("丁 S01E01.strm");
    write(
        old.clone(),
        "/mnt/T/老剧/S01/丁 S01E01.HDR.mkv".as_bytes(),
        0,
    );
    let settings = [
        ("strm.enabled", "true"),
        ("strm.dir", out.path().to_str().unwrap()),
        ("strm.encode", "raw"),
        ("strm.path_prefix", "/mnt"),
        ("paths.target_root", "/T/老剧"),
    ];
    let app = App::prepare(&[("x.mkv", b"x")], &settings);
    app.store.set_dir_id("/T/老剧", 2000).unwrap();
    let mut app = app.start(&url);
    let text = wait(|| fs::read_to_string(&new).map_err(|e| e.to_string()));
    assert_eq!(text, "/mnt/T/老剧/S01/丁 S01E01.mkv");
    assert!(!old.exists());
    app.stop();
}

// ---------------- 普通上传和通知 ----------------

const UPLOAD: [(&str, &str); 6] = [
    ("upload.mode", "rapid_then_upload"),
    ("upload.partsize_mb", "1"),
    ("upload.small_file_mb", "99"),
    ("upload.cleanup_previous_versions", "false"),
    ("retry.max_count", "1"),
    ("upload.max_file_gb", "0.004"),
];

fn sha(data: &[u8]) -> String {
    hex(Sha1::digest(data))
}

#[test]
fn missed_files_are_uploaded_and_announced() {
    let notes: Arc<Mutex<Vec<Value>>> = Arc::default();
    let heard = notes.clone();
    let (url, net) = cloud(move |c, nth| {
        if c.path.starts_with("/api/v1/webhook/") {
            let note: Value = serde_json::from_slice(&c.body).unwrap();
            let bad = note.to_string().contains("坏通知");
            heard.lock().unwrap().push(note);
            return reply(if bad { 500 } else { 200 }, "ok");
        }
        let finish = !c.get("uploadId").is_empty() && c.get("partNumber").is_empty();
        match c.get("filename").as_str() {
            "初始化时命中.mkv" if nth == 2 => hit(),
            "没地址.mkv" => sealed(&json!({"status": 1, "statusmsg": "上传受限"})),
            _ if !c.form.is_empty() => go_upload(c),
            // 第二块第一次断开，换一次再传
            _ if c.get("partNumber") == "2" && nth == 1 => resume_unwind(Box::new("断开")),
            _ if finish && c.path.contains(&hex("被拒绝.mkv")) => fail(10002, "空间不足"),
            _ if finish && c.path.contains(&hex("没确认.mkv")) => reply(203, "<Error/>"),
            _ => None,
        }
    });
    let big: Vec<u8> = (0..2 * MIB + 777).map(|i| (i * 7 % 253) as u8).collect();
    let huge = vec![0; 5 * MIB];
    let files: [(&str, &[u8]); 7] = [
        ("剧/大.mkv", &big),
        ("剧/坏通知.mkv", b"x"),
        ("剧/初始化时命中.mkv", b"y"),
        ("剧/没地址.mkv", b"z"),
        ("剧/被拒绝.mkv", b"r"),
        ("剧/没确认.mkv", b"c"),
        ("剧/太大.mkv", &huge),
    ];
    let mut settings = UPLOAD.to_vec();
    settings.extend([
        ("notify.enabled", "true"),
        ("notify.on", "both"),
        ("notify.retries", "0"),
        ("upload.delete_after_upload", "true"),
        ("upload.concurrency", "4"),
        ("notify.url", &url),
    ]);
    let app = App::prepare(&files, &settings).start(&url);
    app.expect("剧/大.mkv", "已上传", "已通知");
    app.expect("剧/坏通知.mkv", "已上传", "通知下游失败");
    app.expect("剧/初始化时命中.mkv", "已上传", "上传完成");
    app.expect("剧/没地址.mkv", "待重试", "上传受限");
    app.expect("剧/被拒绝.mkv", "待重试", "空间不足");
    app.expect("剧/没确认.mkv", "待重试", "");
    app.expect("剧/太大.mkv", "错误", "超过普通上传上限");
    wait(|| {
        if fs::exists(app.path("剧/大.mkv")).unwrap() {
            Err("没删源文件".into())
        } else {
            Ok(())
        }
    });
    assert!(fs::exists(app.path("剧/被拒绝.mkv")).unwrap());
    let net = net.lock().unwrap();
    assert_eq!(net.objects[&hex("大.mkv")], sha(&big), "拼出来的内容不对");
    let notes = notes.lock().unwrap();
    let note = notes
        .iter()
        .find(|n| n.to_string().contains("大.mkv"))
        .unwrap();
    assert!(
        note.items("data")[0]
            .text("source_file")
            .ends_with("/T/剧/大.mkv"),
        "{note}"
    );
}

#[test]
fn uploads_continue_from_the_breakpoint() {
    const BLOCK: usize = MIB / 2; // 断点是按半兆切的，设置里现在是 1 MB，也要照旧
    let (url, net) = cloud(|c, _| (!c.form.is_empty()).then(|| go_upload(c)).flatten());
    let data: Vec<u8> = (0..3 * BLOCK + 9).map(|i| (i * 13 % 247) as u8).collect();
    // 名字 → 云端已经有哪几块；None 是断点已经失效
    type Point<'a> = (&'a str, Option<&'a [u64]>, &'a [&'a str]);
    let points: [Point; 4] = [
        ("全在.mkv", Some(&[1, 2, 3]), &["4"]),
        ("缺块.mkv", Some(&[1, 3]), &["2", "3", "4"]),
        ("失效.mkv", None, &["1", "2", "3", "4"]),
        ("只差合并.mkv", Some(&[1, 2, 3, 4]), &[]),
    ];
    let files = points.map(|(n, ..)| (n, data.as_slice()));
    let app = App::prepare(&files, &UPLOAD);
    upilot_mini::scanner::Scanner::default()
        .scan(
            &app.store,
            &upilot_mini::config::ScanSettings::new(&app.control.config()),
            true,
        )
        .unwrap();
    for (name, have, _) in points {
        let (id, sha1) = (format!("old-{}", hex(name)), sha(&data).to_uppercase());
        let url = format!("https://bkt.oss-cn-shenzhen.aliyuncs.com/{}", hex(name));
        app.store
            .set(
                &app.path(name),
                &[
                    ("status", &"上传中"),
                    ("stable_count", &9),
                    ("sha1", &sha1),
                    ("upload_id", &id),
                    ("upload_oss_url", &url),
                    ("upload_callback", &r#"{"callback":"c","callback_var":"v"}"#),
                    ("upload_partsize", &(BLOCK as i64)),
                ],
            )
            .unwrap();
        if let Some(have) = have {
            let block = |n: &u64| {
                (
                    *n,
                    data[(*n as usize - 1) * BLOCK..data.len().min(*n as usize * BLOCK)].to_vec(),
                )
            };
            net.lock()
                .unwrap()
                .parts
                .insert(id, have.iter().map(block).collect());
        }
    }
    let app = app.start(&url);
    for (name, _, sent) in points {
        app.expect(name, "已上传", "上传完成");
        let net = net.lock().unwrap();
        assert_eq!(net.objects[&hex(name)], sha(&data), "{name}");
        let puts = net
            .calls
            .iter()
            .filter(|c| c.path.contains(&hex(name)) && !c.get("partNumber").is_empty());
        let puts: Vec<_> = puts.map(|c| c.get("partNumber")).collect();
        // 失效的重新开始，按新设置切成 1 MB 一块
        let sent = if name == "失效.mkv" {
            &["1", "2"][..]
        } else {
            sent
        };
        assert_eq!(puts, sent, "{name}");
    }
}

// ---------------- 扫码登录 ----------------

#[test]
fn login_by_qr_code_saves_only_the_cookie() {
    let cookie = json!({"UID": "1_A", "CID": "2", "SEID": "a\"b\\c"});
    for (states, answer, want) in [
        (
            vec![0, -1, 1, 2],
            json!({"state": 1, "data": {"cookie": cookie}}),
            Ok(()),
        ),
        (vec![1, -2], json!({}), Err("取消")),
        (vec![-1, -1, -1], json!({}), Err("过期")),
        (vec![7], json!({}), Err("没见过的扫码状态")),
        (
            vec![2],
            json!({"state": 0, "code": 40101017, "message": "老乡验证失败"}),
            Err("老乡验证失败"),
        ),
    ] {
        let states = Mutex::new(states.into_iter());
        let (url, _) = cloud(move |c, nth| {
            let body = match c.path.as_str() {
                p if p.ends_with("/token/") => json!({"state": 1, "data": {
                    "uid": format!("u{nth}"), "time": 1, "sign": "s/+=", "qrcode": "https://115.com/scan/x"}}),
                "/get/status/" => {
                    json!({"state": 1, "data": {"status": states.lock().unwrap().next().unwrap()}})
                }
                _ => answer.clone(),
            };
            reply(200, body.to_string())
        });
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.yaml");
        fs::write(
            &path,
            "# 说明\np115:\n  cookie: ''   # 粘贴在这里\n  app: tv\n",
        )
        .unwrap();
        let got = login::run(
            &Config::load_from(&path).unwrap(),
            &Client::new("").with_gateway(&url),
        );
        let text = fs::read_to_string(&path).unwrap();
        match want {
            Ok(()) => {
                got.unwrap();
                let saved = Config::load_from(&path).unwrap().text("p115.cookie");
                assert_eq!(saved, "UID=1_A; CID=2; SEID=a\"b\\c");
                assert!(
                    text.starts_with("# 说明\n") && text.contains("app: tv"),
                    "{text}"
                );
            }
            Err(why) => {
                assert!(got.clone().unwrap_err().contains(why), "{got:?}");
                assert!(text.contains("cookie: ''"), "没登录成功不该改配置");
            }
        }
    }
}

// ---------------- 面板 ----------------

fn raw(port: u16, data: &[u8]) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _ = s.write_all(data).and_then(|()| s.shutdown(Shutdown::Write));
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into()
}

/// 返回 (状态码, 头和正文)。
fn ask(port: u16, method: &str, path: &str, headers: &[&str], body: &str) -> (u16, String) {
    let headers = headers.iter().filter(|h| !h.is_empty());
    let headers: String = headers.map(|h| format!("{h}\r\n")).collect();
    let len = body.len();
    let text = raw(port, format!("{method} {path} HTTP/1.1\r\nHost: nas:1\r\n{headers}Content-Length: {len}\r\n\r\n{body}").as_bytes());
    (
        text.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0),
        text,
    )
}

const JSON: &str = "Content-Type: application/json";

fn api(port: u16, path: &str, body: Option<Value>) -> Value {
    let (method, body) = body.map_or(("GET", String::new()), |b| ("POST", b.to_string()));
    let (_, text) = ask(port, method, path, &[JSON], &body);
    serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap()
}

const PANEL: [(&str, &str); 3] = [
    ("http.enabled", "true"),
    ("http.host", "127.0.0.1"),
    ("http.port", "0"),
];

#[test]
fn panel_controls_the_running_service() {
    let good = "UID=100_A1_1; CID=c; SEID=new";
    let (url, net) = cloud(move |c, _| match c.get("filename").as_str() {
        _ if c.cookie != good => fail(99, "请重新登录"),
        "" => None,
        "命中.mkv" => hit(),
        _ => miss(),
    });
    logging::init("INFO");
    let mut settings = PANEL.to_vec();
    // 间隔设成一小时：下面的每一步都得是点了马上有反应
    settings.extend([
        ("scan.interval_seconds", "3600"),
        ("p115.cookie", "''"),
        ("retry.interval_seconds", "3600"),
    ]);
    let mut app = App::prepare(&[("命中.mkv", b"1"), ("没有.mkv", b"2")], &settings).start(&url);
    let port = app.port();
    let status = |check: &dyn Fn(&Value) -> bool| {
        wait(|| {
            let s = api(port, "/api/status", None);
            if check(&s) { Ok(s) } else { Err(s.to_string()) }
        })
    };
    let save = |values: Value| api(port, "/api/config", Some(json!({"values": values})));
    let s = status(&|s| s["need_cookie"] == true && s["stats"]["total"]["count"] == 2);
    assert_eq!(
        (s["queue"]["待处理"].as_i64(), s["dry_run"].as_bool()),
        (Some(2), Some(false))
    );
    save(json!({"p115.cookie": COOKIE}));
    api(port, "/api/scan", Some(json!({})));
    status(&|s| !s["auth_failed"].is_null() && s["need_cookie"] == false);
    save(json!({"p115.cookie": good}));
    api(port, "/api/retry-now", Some(json!({})));
    status(&|s| {
        s["queue"]["已上传"] == 1 && s["queue"]["待重试"] == 1 && s["auth_failed"].is_null()
    });

    app.expect("没有.mkv", "待重试", "云端还没有");
    let asked = || count(&net, "/4.0/initupload.php");
    let path = app.path("没有.mkv");
    assert_eq!(api(port, "/api/pause", Some(json!({})))["paused"], true);
    sleep(Duration::from_millis(300)); // 等手上那个做完
    let before = asked();
    api(
        port,
        "/api/task",
        Some(json!({"path": path, "action": "upload-now"})),
    );
    sleep(Duration::from_millis(500));
    assert_eq!(asked(), before, "暂停时不该处理");
    api(port, "/api/resume", Some(json!({})));
    wait(|| {
        if asked() > before {
            Ok(())
        } else {
            Err("恢复后没有马上处理".into())
        }
    });

    // 任务列表和单个文件的操作
    let done = api(
        port,
        &format!("/api/tasks?status={}&limit=1", quote("已完成")),
        None,
    );
    assert_eq!(
        (done["total"].as_i64(), done.items("rows").len()),
        (Some(1), 1)
    );
    let found = api(port, &format!("/api/tasks?q={}", quote("没有")), None);
    assert_eq!(found["rows"][0]["path"], path);
    let hit = app.path("命中.mkv");
    let one = api(port, &format!("/api/task?path={}", quote(&hit)), None);
    assert_eq!(one["task"]["upload_mode"], "rapid");
    // 删掉记录之后再扫描，又会重新入队
    assert_eq!(
        api(
            port,
            "/api/task",
            Some(json!({"path": hit, "action": "delete"}))
        )["affected"],
        1
    );
    api(port, "/api/scan", Some(json!({})));
    app.expect("命中.mkv", "待处理", "");
    api(port, "/api/scan", Some(json!({}))); // 隔一轮大小没变才算写完
    app.expect("命中.mkv", "已上传", "命中");
    for (body, code) in [
        (json!({"path": hit, "action": "什么"}), 400),
        (json!({"path": "x", "action": "retry"}), 404),
        (json!([]), 404),
    ] {
        assert_eq!(
            ask(port, "POST", "/api/task", &[JSON], &body.to_string()).0,
            code
        );
    }

    // 设置：马上生效、写进文件；有一项不对就都不改；密码不外传
    let r = save(
        json!({"paths.map": "a => /b\n# x\nc -> d", "http.port": 1234, "upload.concurrency": "3"}),
    );
    assert_eq!(
        (r["ok"].as_bool(), r["restart"].as_bool()),
        (Some(true), Some(true)),
        "{r}"
    );
    assert_eq!(
        save(json!({"scan.stable_rounds": 5, "upload.mode": "没有这种"}))["ok"],
        false
    );
    let saved = Config::load_from(app.control.config().path()).unwrap();
    assert_eq!(
        saved.root()["paths"]["map"],
        json!([{"from": "a", "to": "/b"}, {"from": "c", "to": "/d"}])
    );
    assert_eq!(
        (
            saved.integer("scan.stable_rounds"),
            saved.integer("upload.concurrency")
        ),
        (1, 3)
    );
    let form = api(port, "/api/config", None).to_string();
    assert!(
        form.contains("目录映射") && !form.contains("SEID"),
        "{form}"
    );
    let logs = api(port, "/api/logs?limit=400", None);
    assert!(logs.to_string().contains("界面保存配置") && !logs.to_string().contains("SEID=new"));

    // 本地文件不见了又回来：不能一直留在「错误」
    fs::rename(&path, app.home.path().join("away")).unwrap();
    app.store.set(&path, &[("next_retry_at", &0)]).unwrap();
    api(port, "/api/scan", Some(json!({})));
    app.expect("没有.mkv", "错误", "不存在");
    fs::rename(app.home.path().join("away"), &path).unwrap();
    api(port, "/api/scan", Some(json!({})));
    app.expect("没有.mkv", "待处理", "又出现了");
    api(port, "/api/scan", Some(json!({})));
    app.expect("没有.mkv", "待重试", "云端还没有");
    app.stop();
}

#[test]
fn panel_refuses_strangers() {
    for mode in ["basic", "form"] {
        let mut settings = PANEL.to_vec();
        settings.extend([
            ("p115.cookie", "''"),
            ("http.auth.enabled", "true"),
            ("http.auth.mode", mode),
            ("http.auth.password", "'密 码+1'"),
        ]);
        let app = App::prepare(&[], &settings).start("http://127.0.0.1:9");
        let port = app.port();
        let get = |path: &str, header: &str| ask(port, "GET", path, &[header], "");
        let basic = format!("Authorization: Basic {}", STANDARD.encode("admin:密 码+1"));
        assert_eq!(get("/health", "").0, 200, "健康检查不要密码");
        let (code, text) = get("/x?a=1", "");
        match mode {
            "basic" => assert!(
                code == 401 && text.contains("WWW-Authenticate: Basic"),
                "{text}"
            ),
            _ => assert!(
                code == 302 && text.contains("Location: /login?next=%2Fx%3Fa%3D1"),
                "{text}"
            ),
        }
        assert_eq!(get("/api/status", "").0, 401);
        assert_eq!(get("/api/status", &basic).0, 200);
        assert_eq!(get("/api/status", "Authorization: Bearer 密 码+1").0, 200);
        assert_eq!(
            get(&format!("/api/status?token={}", quote("密 码+1")), "").0,
            200
        );
        let log_in = |password: &str, extra: &str| {
            let body = format!(
                "username=admin&password={}&next=//evil.com",
                quote(password)
            );
            ask(
                port,
                "POST",
                "/login",
                &["Content-Type: application/x-www-form-urlencoded", extra],
                &body,
            )
        };
        let mut session = String::new();
        if mode == "form" {
            let (code, text) = log_in("密 码+1", "");
            assert!(
                code == 302 && text.contains("Location: /\r\n"),
                "只能跳回本站：{text}"
            );
            let cookie = text
                .split("Set-Cookie: ")
                .nth(1)
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            session = format!("Cookie: a=b; {cookie}");
            assert_eq!(get("/api/status", &session).0, 200);
            assert_eq!(
                get("/api/status", &format!("{session}x")).0,
                401,
                "签名改过的不认"
            );
            assert_eq!(log_in("密 码+1", "Origin: http://evil.example").0, 403);
            assert!(
                get("/login?next=%22%3E%3Cscript%3E", "")
                    .1
                    .contains("value=\"/\"")
            );
        }
        for _ in 0..5 {
            assert_eq!(get("/api/status?token=x", "").0, 401);
        }
        assert_eq!(get("/api/status", &basic).0, 429, "输错 5 次要锁住");
        assert_eq!(
            get("/api/status?token=x", "X-Real-IP: 9.9.9.9").0,
            429,
            "没开反向代理就不看转发头"
        );
        if mode == "form" {
            assert_eq!(log_in("密 码+1", "").0, 429);
            assert_eq!(get("/api/status", &session).0, 200, "已登录的不受影响");
        }
    }
}

#[test]
fn panel_survives_cross_site_and_broken_requests() {
    let mut settings = PANEL.to_vec();
    settings.push(("p115.cookie", "''"));
    let app = App::prepare(&[], &settings).start("http://127.0.0.1:9");
    let port = app.port();
    let evil = r#"{"values":{"upload.delete_after_upload":true}}"#;
    for header in [
        "Sec-Fetch-Site: cross-site",
        "Origin: null",
        "Origin: http://evil.example",
        "Origin: http://nas:1.evil.com",
        "Referer: http://evil.example/x",
    ] {
        assert_eq!(
            ask(port, "POST", "/api/config", &[JSON, header], evil).0,
            403,
            "{header}"
        );
    }
    assert_eq!(
        ask(
            port,
            "POST",
            "/api/config",
            &["Content-Type: text/plain"],
            evil
        )
        .0,
        403,
        "跨站表单只能发文本"
    );
    for header in [
        "Sec-Fetch-Site: same-origin",
        "Origin: http://nas:1",
        "Referer: https://nas:1/x",
        "X: y",
    ] {
        assert_eq!(
            ask(port, "POST", "/api/scan", &[JSON, header], "{}").0,
            200,
            "{header}"
        );
    }
    assert!(!app.control.config().flag("upload.delete_after_upload"));

    let post = "POST /api/config HTTP/1.1\r\nContent-Type: application/json\r\n";
    let long = "x".repeat(70_000);
    let (many, deep) = ("a: b\r\n".repeat(101), "[".repeat(200_000));
    for (request, code) in [
        ("GET / HT".into(), ""),
        (format!("GET / HTTP/1.1\r\n{many}\r\n"), "400"),
        (format!("GET / HTTP/1.1\r\nA: {long}\r\n\r\n"), "431"),
        (
            format!("{post}Content-Length: 99999999999\r\n\r\n{{}}"),
            "413",
        ),
        (format!("{post}Content-Length: 50\r\n\r\n{{}}"), "400"),
        (
            format!("{post}Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            "411",
        ),
        (format!("{post}Content-Length: 200000\r\n\r\n{deep}"), "400"),
        (
            "GET /api/tasks?limit=99999999999999999999&offset=9223372036854775807 HTTP/1.1\r\n\r\n"
                .into(),
            "200",
        ),
        ("GET /api/task?path=%00%ff HTTP/1.1\r\n\r\n".into(), "404"),
        ("GET /static/../config.yaml HTTP/1.1\r\n\r\n".into(), "404"),
        ("PUT / HTTP/1.1\r\n\r\n".into(), "501"),
    ] {
        let got = raw(port, request.as_bytes());
        assert_eq!(
            got.get(9..12).unwrap_or(""),
            code,
            "{}",
            request.chars().take(80).collect::<String>()
        );
    }
    let mut noise = fastrand::Rng::with_seed(1);
    for _ in 0..300 {
        let mut bytes = format!("{post}Content-Length: 13\r\n\r\n{{\"values\":{{}}}}").into_bytes();
        for _ in 0..noise.usize(1..9) {
            let i = noise.usize(..bytes.len());
            bytes[i] = noise.u8(..);
        }
        raw(port, &bytes);
    }
    // 一堆发了一半就不动的连接，不能把面板占死
    let stuck: Vec<_> = (0..40)
        .map(|_| {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(b"GET / HT").unwrap();
            s
        })
        .collect();
    assert_eq!(ask(port, "GET", "/health", &[], "").0, 200);
    drop(stuck);
    for page in ["/", "/static/app.js", "/static/app.css"] {
        let (code, text) = ask(port, "GET", page, &["Accept-Encoding: gzip"], "");
        assert!(
            code == 200 && text.contains("Content-Encoding: gzip"),
            "{page}"
        );
    }
}
