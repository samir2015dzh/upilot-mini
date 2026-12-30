//! 让内核告诉我们哪些目录有动静（inotify），没动静的就不用每轮重看。
//!
//! 只有本机文件系统的改动内核才全都知道。网络盘、mergerfs 这类，或者目录多到超出系统上限时不能用，
//! `Watch` 就建不起来，扫描退回每轮全看。

use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;

use rustix::fs::inotify::{self, CreateFlags, ReadFlags, Reader, WatchFlags};
use rustix::fs::statfs;
use rustix::io::Errno;

/// ext、xfs、btrfs、zfs、f2fs、bcachefs、tmpfs、overlay
const LOCAL: [u32; 8] = [
    0xEF53,
    0x5846_5342,
    0x9123_683E,
    0x2FC1_2FC1,
    0xF2F5_2010,
    0xCA45_1A4E,
    0x0102_1994,
    0x794C_7630,
];

pub struct Watch {
    fd: OwnedFd,
    dirs: HashMap<i32, Rc<str>>,
    known: HashSet<Rc<str>>,
    /// 已经确认是本机文件系统的设备
    devices: HashSet<u64>,
}

impl Watch {
    pub fn new() -> Result<Self, String> {
        let flags = CreateFlags::NONBLOCK | CreateFlags::CLOEXEC;
        Ok(Self {
            fd: inotify::init(flags).map_err(|e| e.to_string())?,
            dirs: HashMap::new(),
            known: HashSet::new(),
            devices: HashSet::new(),
        })
    }

    pub fn knows(&self, dir: &str) -> bool {
        self.known.contains(dir)
    }

    /// 开始盯一个目录。要在列目录之前调用，才不会漏掉列完之后的改动。
    pub fn add(&mut self, dir: &str, md: &Metadata) -> Result<(), String> {
        if !self.devices.contains(&md.dev()) {
            let kind = statfs(dir).map_err(|e| e.to_string())?.f_type as u32;
            if !LOCAL.contains(&kind) {
                return Err(format!("{dir} 不在本机文件系统上"));
            }
            self.devices.insert(md.dev());
        }
        let flags = WatchFlags::CREATE
            | WatchFlags::MODIFY
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::ATTRIB
            | WatchFlags::MOVE
            | WatchFlags::DELETE
            | WatchFlags::ONLYDIR
            | WatchFlags::EXCL_UNLINK;
        let id = inotify::add_watch(&self.fd, dir, flags).map_err(|e| match e {
            Errno::NOSPC => "目录太多，超出系统上限 fs.inotify.max_user_watches".into(),
            e => e.to_string(),
        })?;
        let dir: Rc<str> = dir.into();
        if let Some(old) = self.dirs.insert(id, dir.clone())
            && old != dir
        {
            return Err(format!("{old} 和 {dir} 是同一个目录"));
        }
        self.known.insert(dir);
        Ok(())
    }

    /// 上次之后有动静的目录。None 是说不清楚（目录被移走或删掉、事件太多），要全部重看。
    pub fn changed(&self) -> Option<HashSet<Rc<str>>> {
        let mut out = HashSet::new();
        let mut buf = [MaybeUninit::uninit(); 16 * 1024];
        let mut events = Reader::new(&self.fd, &mut buf);
        loop {
            let event = match events.next() {
                Ok(e) => e,
                Err(Errno::AGAIN) => return Some(out),
                Err(Errno::INTR) => continue,
                Err(_) => return None,
            };
            let what = event.events();
            let left = what.intersects(ReadFlags::MOVED_FROM | ReadFlags::DELETE);
            if what.intersects(ReadFlags::QUEUE_OVERFLOW | ReadFlags::UNMOUNT)
                || (left && what.contains(ReadFlags::ISDIR))
            {
                return None;
            }
            out.extend(self.dirs.get(&event.wd()).cloned());
        }
    }
}
