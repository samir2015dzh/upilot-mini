//! 对着编译好的程序跑：dry-run 不碰真实数据，不支持的设置要说清楚。

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

fn command(dir: &Path, args: &[&str], extra: &str) -> Command {
    let d = dir.display();
    let config = format!(
        "p115: {{cookie: 'UID=1_A1_1; CID=c; SEID=s'}}\n\
         paths: {{source: {d}/src, target_root: /T}}\n\
         state: {{db: {d}/state.db}}\n\
         scan: {{interval_seconds: 2, stable_rounds: 1}}\n\
         retry: {{interval_seconds: 1}}\n{extra}\n"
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
        log.contains("本该移入回收站：剧 S01E01"),
        "没演练到洗版：{log}"
    );
    assert_eq!(fs::read(dir.join("state.db")).unwrap(), before);
    assert!(!dir.join("state.db.bak").exists());
    assert_eq!(fs::read_dir(dir.join("tmp")).unwrap().count(), 0);
}

#[test]
fn refuses_modes_that_are_not_ported() {
    let tmp = tempfile::tempdir().unwrap();
    let extra = "upload: {mode: rapid_then_upload}";
    let out = command(tmp.path(), &["run"], extra).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("rapid_only"));
    assert!(!tmp.path().join("state.db").exists());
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
