//! 对着编译好的程序跑：dry-run 不碰真实数据，不支持的设置要说清楚。

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

fn free_port() -> u16 {
    let l = TcpListener::bind("0.0.0.0:0").unwrap();
    l.local_addr().unwrap().port()
}

fn command(dir: &Path, args: &[&str], extra: &str) -> Command {
    let d = dir.display();
    let config = format!(
        "p115: {{cookie: 'UID=1_A1_1; CID=c; SEID=s'}}\n\
         paths: {{source: {d}/src, target_root: /T}}\n\
         state: {{db: {d}/state.db}}\n\
         scan: {{interval_seconds: 2, stable_rounds: 1}}\n\
         retry: {{interval_seconds: 1}}\n\
         http: {{port: {}}}\n{extra}\n",
        free_port()
    );
    fs::write(dir.join("config.yaml"), config).unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::create_dir_all(dir.join("tmp")).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_upilot-mini"));
    c.args(args)
        .env("UPILOT_CONFIG", dir.join("config.yaml"))
        .env("TMPDIR", dir.join("tmp"))
        .env_remove("P115_COOKIE")
        .env_remove("UPILOT_SOURCE")
        .env_remove("UPILOT_TARGET_ROOT")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn terminate(child: Child) -> (Option<i32>, String) {
    let pid = child.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    (out.status.code(), text.into_owned())
}

#[test]
fn dry_run_touches_neither_files_nor_the_real_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut first = command(dir, &["scan-once"], "");
    fs::write(dir.join("src/a.mkv"), "content").unwrap();
    fs::write(dir.join("src/剧 S01E01.mkv"), "old").unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    let file = fs::File::options()
        .write(true)
        .open(dir.join("src/剧 S01E01.mkv"));
    file.unwrap().set_modified(old).unwrap();
    fs::write(dir.join("src/剧 S01E01.v2.mkv"), "newer").unwrap();
    assert!(first.output().unwrap().status.success());
    let before = fs::read(dir.join("state.db")).unwrap();

    let extra = "upload: {delete_after_upload: true}";
    let child = command(dir, &["run", "--dry-run"], extra).spawn().unwrap();
    // 模拟的 115 前两次说没有，第三次命中：等够三轮以上
    sleep(Duration::from_secs(11));
    let copies = fs::read_dir(dir.join("tmp")).unwrap().count();
    let (code, log) = terminate(child);
    assert_eq!(code, Some(0), "{log}");
    assert_eq!(copies, 1, "应在临时目录里用状态库的副本");
    assert!(
        log.contains("秒传命中：a.mkv"),
        "没跑到命中，这个测试就没意义：{log}"
    );
    assert!(dir.join("src/a.mkv").exists(), "dry-run 删了真文件：{log}");
    assert!(
        log.contains("已把旧版 剧 S01E01.mkv 移入 115 回收站"),
        "没走到洗版：{log}"
    );
    assert_eq!(fs::read(dir.join("state.db")).unwrap(), before);
    assert!(!dir.join("state.db.bak").exists());
    assert_eq!(fs::read_dir(dir.join("tmp")).unwrap().count(), 0);
}

#[test]
fn dry_run_uploads_and_notifies_nobody() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let hook = TcpListener::bind("127.0.0.1:0").unwrap();
    hook.set_nonblocking(true).unwrap();
    let extra = format!(
        "upload: {{mode: rapid_then_upload, delete_after_upload: true}}\n\
         notify: {{enabled: true, on: both, url: 'http://{}'}}\n\
         strm: {{enabled: true, dir: {}/tmp, url: 'http://h'}}",
        hook.local_addr().unwrap(),
        dir.display()
    );
    let mut c = command(dir, &["run", "--dry-run"], &extra);
    fs::write(dir.join("src/a.mkv"), "content").unwrap();
    let child = c.spawn().unwrap();
    sleep(Duration::from_secs(5));
    let (code, log) = terminate(child);
    assert_eq!(code, Some(0), "{log}");
    // 小文件，第一次没命中就转普通上传
    assert!(log.contains("分块上传完成：a.mkv"), "{log}");
    assert!(dir.join("src/a.mkv").exists(), "dry-run 删了真文件：{log}");
    assert!(hook.accept().is_err(), "dry-run 发了通知");
    assert!(!dir.join("tmp/T").exists(), "dry-run 生成了 strm");
}

#[test]
fn stops_quickly_and_backs_up_privately() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    // 没有 cookie：只扫描，不联网
    let mut c = command(tmp.path(), &["run"], "");
    let config = fs::read_to_string(tmp.path().join("config.yaml")).unwrap();
    let config = config.replace("UID=1_A1_1; CID=c; SEID=s", "");
    fs::write(tmp.path().join("config.yaml"), config).unwrap();
    let child = c.spawn().unwrap();
    sleep(Duration::from_millis(1500));
    let start = Instant::now();
    let (code, log) = terminate(child);
    assert_eq!(code, Some(0), "{log}");
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(log.contains("还没有 115 cookie"), "{log}");
    let mode = fs::metadata(tmp.path().join("state.db.bak"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn healthcheck_follows_the_running_panel() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let child = command(dir, &["run", "--dry-run"], "").spawn().unwrap();
    let check = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_upilot-mini"));
        let c = c
            .arg("healthcheck")
            .env("UPILOT_CONFIG", dir.join("config.yaml"));
        c.output().unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check().status.success() && Instant::now() < deadline {
        sleep(Duration::from_millis(100));
    }
    // 面板上改了端口、还没重启：实际监听的仍是原来的
    let config = fs::read_to_string(dir.join("config.yaml")).unwrap();
    let port = fs::read_to_string(dir.join(".http_port")).unwrap();
    let other = free_port().to_string();
    fs::write(dir.join("config.yaml"), config.replace(&port, &other)).unwrap();
    let out = check();
    let (_, log) = terminate(child);
    assert!(out.status.success(), "{out:?}\n{log}");
    assert_eq!(check().status.code(), Some(1), "服务停了还说正常");
}

#[test]
fn busy_port_is_explained() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = command(tmp.path(), &["run"], "");
    let taken = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let path = tmp.path().join("config.yaml");
    let config = fs::read_to_string(&path).unwrap();
    let head = config.split("http:").next().unwrap();
    fs::write(&path, format!("{head}http: {{port: {port}}}\n")).unwrap();
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let error = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        error.contains(&format!("面板监听不了 0.0.0.0:{port}")),
        "{error}"
    );
}
