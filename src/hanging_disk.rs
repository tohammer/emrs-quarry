//! A disk for tests that really stops answering, as a network one whose server is gone: a FUSE file system that shows a
//! directory and can hold its answers. Linux only; needs `/dev/fuse` and `fusermount3`, and no root.
//!
//! A process of its own serves it, never that of the test: Linux does not end a process while one of its threads waits
//! for such an answer, so one that serves itself would wait for itself forever. The test binary is that process too, see
//! [`serve`]. It answers again and unmounts when its standard input closes, which happens however the test ends. When the
//! test process is being ended while the disk hangs, or a hang lasts longer than [`LIMIT`], it unmounts and exits, which
//! ends the wait of every thread with an error.
//!
//! What changes in the directory behind the disk, [`Disk::behind`], makes no event at [`Disk::path`], as when another
//! machine changes it. The kernel keeps nothing it was told, so every look at a path asks the disk.

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, MountOption,
    OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite,
    Request, Session, TimeOrNow, WriteFlags,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::os::unix::process::{CommandExt, parent_id};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tempfile::TempDir;

/// How long the disk hangs at most, only so that a failed test ends.
const LIMIT: Duration = Duration::from_secs(60);

/// How long the test waits for the process that serves the disk.
const WAIT: Duration = Duration::from_secs(10);

/// Names the directory that [`serve`] is to serve.
const SERVE: &str = "QUARRY_TEST_SERVE_DISK";

/// When set, a test that needs FUSE fails without it instead of being skipped.
const REQUIRE: &str = "QUARRY_TEST_REQUIRE_FUSE";

/// A mounted disk; dropping it lets it answer and unmounts it.
pub struct Disk {
    server: Child,
    orders: Option<ChildStdin>,
    /// The lines that the server writes.
    news: Receiver<String>,
    dir: TempDir,
}

impl Disk {
    /// Mounts an empty disk. Without FUSE this says so and returns `None`, for the test to end, or panics when
    /// `QUARRY_TEST_REQUIRE_FUSE` is set.
    pub fn mount() -> Option<Disk> {
        let problem = match missing() {
            Some(missing) => missing,
            None => match Disk::try_mount(TempDir::new().unwrap()) {
                Ok(disk) => return Some(disk),
                Err(problem) => problem,
            },
        };
        assert!(
            std::env::var_os(REQUIRE).is_none_or(|v| v.is_empty()),
            "{REQUIRE} is set, but there is no FUSE: {problem}"
        );
        let test = std::thread::current().name().unwrap_or("a test").to_string();
        // Not with `eprintln`, whose output is not shown when a test passes.
        let _ = writeln!(std::io::stderr(), "skipped {test}: no FUSE: {problem}");
        None
    }

    /// Mounts it in `dir`.
    fn try_mount(dir: TempDir) -> Result<Disk, String> {
        for name in ["disk", "behind"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        // Whatever ends the tests with one of these signals can send it to this process too, which must unmount first.
        let mut server = Command::new("sh")
            .args(["-c", r#"trap "" HUP INT TERM; exec "$0" "$@""#])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "hanging_disk::serve", "--ignored", "--nocapture"])
            .env(SERVE, dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let (tell, news) = channel();
        let lines = BufReader::new(server.stderr.take().unwrap()).lines();
        std::thread::spawn(move || lines.map_while(Result::ok).try_for_each(|line| tell.send(line)));
        let disk = Disk { orders: server.stdin.take(), server, news, dir };
        let answer = disk.wait_for(&["mounted", "failed"]);
        if answer == "mounted" { Ok(disk) } else { Err(answer) }
    }

    /// The top directory of the disk.
    pub fn path(&self) -> PathBuf {
        // The disk may hang, so only what is above it is looked at.
        self.dir.path().canonicalize().unwrap().join("disk")
    }

    /// The directory that the disk shows, on a disk that answers.
    pub fn behind(&self) -> PathBuf {
        self.dir.path().join("behind")
    }

    /// The disk answers nothing from now on.
    pub fn hold(&self) {
        self.hold_after(0);
    }

    /// The disk answers `requests` more requests of the kernel, and then nothing.
    pub fn hold_after(&self, requests: usize) {
        self.order(&format!("hold {requests}"));
        self.wait_for(&["holding"]);
    }

    /// The disk answers again.
    pub fn answer(&self) {
        self.order("answer");
        self.wait_for(&["answering"]);
    }

    /// Waits until somebody waits for the disk, which was told to hold; returns for what.
    pub fn wait_held(&self) -> String {
        self.wait_for(&["held"])
    }

    /// As [`Disk::wait_held`], but gives up after `limit`.
    pub fn held_within(&self, limit: Duration) -> Option<String> {
        self.next_news(&["held"], limit).ok()
    }

    fn order(&self, order: &str) {
        writeln!(self.orders.as_ref().unwrap(), "{order}").expect("the disk's server runs");
    }

    fn wait_for(&self, news: &[&str]) -> String {
        self.next_news(news, WAIT).unwrap_or_else(|seen| panic!("the disk's server did not say {news:?}, but {seen:?}"))
    }

    /// The next line that begins with one of `news`; without one within `limit` the lines that came instead.
    fn next_news(&self, news: &[&str], limit: Duration) -> Result<String, Vec<String>> {
        let end = Instant::now() + limit;
        let mut seen = Vec::new();
        while let Ok(line) = self.news.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if news.iter().any(|news| line.starts_with(news)) {
                return Ok(line);
            }
            seen.push(line);
        }
        Err(seen)
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        drop(self.orders.take());
        let end = Instant::now() + WAIT;
        while matches!(self.server.try_wait(), Ok(None)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.server.kill();
        let _ = self.server.wait();
        let path = self.path();
        if is_mounted(&path) {
            let _ = unmount(&path).status();
        }
        if is_mounted(&path) {
            // Never to be deleted through the mount.
            self.dir.disable_cleanup(true);
            assert!(std::thread::panicking(), "{} is still mounted", path.display());
        }
    }
}

/// What is missing for FUSE.
fn missing() -> Option<String> {
    let device = std::fs::File::options().read(true).write(true).open("/dev/fuse");
    let helper = Command::new("fusermount3").arg("-V").output();
    match (device, helper) {
        (Err(e), _) => Some(format!("cannot open /dev/fuse: {e}")),
        (_, Err(e)) => Some(format!("cannot run fusermount3: {e}")),
        _ => None,
    }
}

fn is_mounted(path: &Path) -> bool {
    // As the kernel writes it there.
    let mut escaped = Vec::new();
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b' ' | b'\t' | b'\n' | b'\\' => escaped.extend(format!("\\{byte:03o}").bytes()),
            _ => escaped.push(byte),
        }
    }
    let mounts = std::fs::read("/proc/self/mounts").unwrap();
    mounts.split(|&b| b == b'\n').any(|line| line.split(|&b| b == b' ').nth(1) == Some(&escaped[..]))
}

/// Such a path is found among the mounts.
#[test]
fn hanging_disk_at_an_unusual_path() {
    let Some(disk) = Disk::mount() else { return };
    let dir = tempfile::Builder::new().prefix("a b\tc\\d\ne").tempdir().unwrap();
    let unusual = Disk::try_mount(dir).unwrap();
    let (path, other) = (unusual.path(), disk.path());
    assert!(is_mounted(&path) && is_mounted(&other));
    drop(unusual);
    assert!(!is_mounted(&path) && is_mounted(&other));
}

/// Unmounts also while somebody uses the disk. It does not ask the disk for anything.
fn unmount(path: &Path) -> Command {
    let mut command = Command::new("fusermount3");
    command.args(["-u", "-q", "-z", "--"]).arg(path);
    command
}

/// Not a test, but the process that serves a disk; [`Disk::mount`] starts it. Takes orders from its standard input and
/// writes what happens to its standard error.
#[test]
#[ignore = "serves the disk of other tests, which start it"]
fn serve() {
    let Some(dir) = std::env::var_os(SERVE).map(PathBuf::from) else { return };
    let path = dir.join("disk");
    let gate = Arc::new(Gate { path: path.clone(), passes: Mutex::new(usize::MAX), changed: Condvar::new() });
    let mirror = Mirror { gate: gate.clone(), paths: Mutex::new(HashMap::from([(INodeNo::ROOT, dir.join("behind"))])) };
    let mut config = Config::default();
    config.mount_options = vec![MountOption::FSName("quarry-test".to_string())];
    let session = match Session::new(mirror, &path, &config) {
        Ok(session) => session,
        Err(e) => return eprintln!("failed: {e}"),
    };
    std::thread::spawn(move || session.run());
    eprintln!("mounted");
    for order in std::io::stdin().lines().map_while(Result::ok) {
        let hold = order.strip_prefix("hold ").map(|requests| requests.parse().unwrap());
        let mut passes = gate.passes.lock().unwrap();
        *passes = hold.unwrap_or(usize::MAX);
        gate.changed.notify_all();
        // Before the next request can tell that it is held.
        eprintln!("{}", if hold.is_some() { "holding" } else { "answering" });
    }
    *gate.passes.lock().unwrap() = usize::MAX;
    gate.changed.notify_all();
    let _ = unmount(&path).status();
    std::process::exit(0);
}

/// Whether the process that started this one is being ended, though a thread of it may still wait for the disk.
fn is_parent_ending() -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", parent_id())).unwrap_or_default();
    stat.rsplit_once(") ").is_none_or(|(_, rest)| rest.starts_with(['Z', 'X']))
}

/// Holds the answers.
struct Gate {
    path: PathBuf,
    /// How many more requests are answered; [`usize::MAX`] for all.
    passes: Mutex<usize>,
    changed: Condvar,
}

impl Gate {
    /// Every request passes here before it is answered. The requests come one after another, so one waits here and the
    /// others in the kernel.
    fn pass(&self, request: &str, path: &Path) {
        let mut passes = self.passes.lock().unwrap();
        if *passes == 0 {
            eprintln!("held: {request} {}", path.display());
        }
        let begin = Instant::now();
        while *passes == 0 {
            passes = self.changed.wait_timeout(passes, Duration::from_millis(100)).unwrap().0;
            if *passes == 0 && (begin.elapsed() > LIMIT || is_parent_ending()) {
                let _ = unmount(&self.path).spawn();
                std::process::exit(1);
            }
        }
        if *passes < usize::MAX {
            *passes -= 1;
        }
    }
}

/// Shows a directory. Only what the tests need: files and directories, no links.
struct Mirror {
    gate: Arc<Gate>,
    /// The paths behind the disk, by the inode numbers that the kernel was told.
    paths: Mutex<HashMap<INodeNo, PathBuf>>,
}

/// For how long the kernel may use an answer again.
const TTL: Duration = Duration::ZERO;

impl Mirror {
    fn path(&self, request: &str, ino: INodeNo) -> PathBuf {
        let path = self.paths.lock().unwrap()[&ino].clone();
        self.gate.pass(request, &path);
        path
    }

    fn below(&self, request: &str, parent: INodeNo, name: &OsStr) -> PathBuf {
        let path = self.paths.lock().unwrap()[&parent].join(name);
        self.gate.pass(request, &path);
        path
    }

    fn reply_entry(&self, path: PathBuf, reply: ReplyEntry) {
        match attr(&path) {
            Ok(attr) => {
                self.paths.lock().unwrap().insert(attr.ino, path);
                reply.entry(&TTL, &attr, Generation(0));
            }
            Err(e) => reply.error(e),
        }
    }
}

fn attr(path: &Path) -> Result<FileAttr, Errno> {
    Ok(FileAttr::try_from(&path.symlink_metadata()?)?)
}

fn reply_empty(result: std::io::Result<()>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e.into()),
    }
}

impl Filesystem for Mirror {
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.reply_entry(self.below("lookup", parent, name), reply);
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match attr(&self.path("getattr", ino)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    /// Only the size, for files that are written anew.
    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let path = self.path("setattr", ino);
        let set = |size| std::fs::File::options().write(true).open(&path)?.set_len(size);
        match size.map_or(Ok(()), set).map_err(Errno::from).and_then(|()| attr(&path)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn mknod(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _: Owner,
        reply: ReplyEntry,
    ) {
        let path = self.below("mknod", parent, name);
        match std::fs::File::create_new(&path) {
            Ok(_) => self.reply_entry(path, reply),
            Err(e) => reply.error(e.into()),
        }
    }

    fn mkdir(&self, _: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, _: Owner, reply: ReplyEntry) {
        let path = self.below("mkdir", parent, name);
        match std::fs::create_dir(&path) {
            Ok(()) => self.reply_entry(path, reply),
            Err(e) => reply.error(e.into()),
        }
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        reply_empty(std::fs::remove_file(self.below("unlink", parent, name)), reply);
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        reply_empty(std::fs::remove_dir(self.below("rmdir", parent, name)), reply);
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        _: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let to = self.paths.lock().unwrap()[&new_parent].join(new_name);
        let from = self.below("rename", parent, name);
        let result = std::fs::rename(&from, &to);
        if result.is_ok() {
            for path in self.paths.lock().unwrap().values_mut() {
                if let Ok(rest) = path.strip_prefix(&from) {
                    *path = to.components().chain(rest.components()).collect();
                }
            }
        }
        reply_empty(result, reply);
    }

    fn open(&self, _: &Request, ino: INodeNo, _: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        self.path("open", ino);
        // Past the cache, so that every read asks.
        reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match std::fs::read(self.path("read", ino)) {
            Ok(text) => {
                let rest = &text[text.len().min(offset as usize)..];
                reply.data(&rest[..rest.len().min(size as usize)]);
            }
            Err(e) => reply.error(e.into()),
        }
    }

    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let file = std::fs::File::options().write(true).open(self.path("write", ino));
        match file.and_then(|file| file.write_all_at(data, offset)) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e.into()),
        }
    }

    fn readdir(&self, _: &Request, ino: INodeNo, _: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let entries = std::fs::read_dir(self.path("readdir", ino)).and_then(|dir| dir.collect::<Result<Vec<_>, _>>());
        let mut entries = match entries {
            Ok(entries) => entries,
            Err(e) => return reply.error(e.into()),
        };
        // The same order each time, since it can take several requests.
        entries.sort_by_key(|entry| entry.file_name());
        for (i, entry) in entries.iter().enumerate().skip(offset as usize) {
            let kind = entry.file_type().ok().and_then(FileType::from_std).unwrap_or(FileType::RegularFile);
            if reply.add(INodeNo(1), i as u64 + 1, kind, entry.file_name()) {
                break;
            }
        }
        reply.ok();
    }
}
