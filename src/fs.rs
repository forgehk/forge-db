//! The storage interface, a real implementation, and a simulated one that can lose power.
//!
//! The engine never touches `std::fs` directly. It goes through [`Fs`], which has
//! exactly the operations a write-ahead-logged store needs: append, sync, rename,
//! remove, list, and sync the directory.
//!
//! [`SimFs`] keeps every file in memory and tracks what would survive a power cut:
//!
//! * bytes appended to a file are volatile until the file is synced;
//! * creating, renaming and removing names is volatile until the directory is synced.
//!
//! `crash()` cuts the power. With torn writes off, everything volatile is lost.
//! With torn writes on (the default) the disk is less kind and more realistic:
//! a random prefix of each file's unsynced bytes survives, sometimes with a
//! flipped bit in it, and so does a random prefix of the directory changes made
//! since the last directory sync. A file can therefore come back with its name
//! intact, half its contents missing, and the last part of what is left wrong.
//! Bytes that were synced are never touched.
//!
//! A crash can also be armed to happen at the Nth storage operation from now.
//! That operation fails part way through, and every operation after it fails.
//!
//! The simulated disk can also be told to lie about syncs, which is how the
//! tests prove that the crash checker notices lost data.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub trait WritableFile: Send {
    fn append(&mut self, data: &[u8]) -> io::Result<()>;
    fn sync(&mut self) -> io::Result<()>;
}

pub trait RandomAccessFile: Send + Sync {
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>>;
    /// The size of the file in bytes.
    fn size(&self) -> io::Result<u64>;
}

/// A flat directory of files, which is all a database directory is.
pub trait Fs: Send + Sync {
    /// Create an empty file, replacing any file of the same name.
    fn create(&self, name: &str) -> io::Result<Box<dyn WritableFile>>;
    fn open(&self, name: &str) -> io::Result<Arc<dyn RandomAccessFile>>;
    fn read_all(&self, name: &str) -> io::Result<Vec<u8>>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn remove(&self, name: &str) -> io::Result<()>;
    fn list(&self) -> io::Result<Vec<String>>;
    fn exists(&self, name: &str) -> bool;
    /// Make every create, rename and remove so far durable.
    fn sync_dir(&self) -> io::Result<()>;
}

// ------------------------------------------------------------------ the real thing

/// The name of the lock file inside a database directory.
pub const LOCK: &str = "LOCK";

pub struct RealFs {
    dir: PathBuf,
    // Held open for as long as this handle lives; dropping it releases the lock.
    _lock: File,
}

impl RealFs {
    /// Use `dir`, creating it if needed, and take an exclusive lock on it.
    ///
    /// Fails with [`io::ErrorKind::WouldBlock`] while another handle, in this
    /// process or any other, has the same directory open. The lock belongs to
    /// the open file, so the operating system drops it when the process dies.
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<RealFs> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let _lock = lock_dir(&dir)?;
        Ok(RealFs { dir, _lock })
    }
}

fn locked(dir: &std::path::Path) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, format!("{} is already open in another handle or process", dir.display()))
}

#[cfg(unix)]
fn lock_dir(dir: &std::path::Path) -> io::Result<File> {
    use std::os::raw::c_int;
    use std::os::unix::io::AsRawFd;

    extern "C" {
        fn flock(fd: c_int, operation: c_int) -> c_int;
    }
    // The same values on Linux, macOS and the BSDs.
    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;

    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join(LOCK))?;
    // SAFETY: flock only reads the descriptor, which `file` keeps open for the duration of the call.
    if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        let err = io::Error::last_os_error();
        return Err(if err.kind() == io::ErrorKind::WouldBlock { locked(dir) } else { err });
    }
    Ok(file)
}

#[cfg(windows)]
fn lock_dir(dir: &std::path::Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    const ERROR_SHARING_VIOLATION: i32 = 32;
    // Opening with no sharing allowed is the lock: nobody else can open the file until this handle closes.
    OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(dir.join(LOCK)).map_err(|err| {
        if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
            locked(dir)
        } else {
            err
        }
    })
}

#[cfg(not(any(unix, windows)))]
fn lock_dir(dir: &std::path::Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join(LOCK))
}

struct RealWritable(File);

impl WritableFile for RealWritable {
    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        self.0.write_all(data)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.0.sync_all()
    }
}

struct RealReadable(Mutex<File>);

impl RandomAccessFile for RealReadable {
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut file = self.0.lock().unwrap();
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.0.lock().unwrap().metadata()?.len())
    }
}

impl Fs for RealFs {
    fn create(&self, name: &str) -> io::Result<Box<dyn WritableFile>> {
        let file = OpenOptions::new().write(true).create(true).truncate(true).open(self.dir.join(name))?;
        Ok(Box::new(RealWritable(file)))
    }

    fn open(&self, name: &str) -> io::Result<Arc<dyn RandomAccessFile>> {
        Ok(Arc::new(RealReadable(Mutex::new(File::open(self.dir.join(name))?))))
    }

    fn read_all(&self, name: &str) -> io::Result<Vec<u8>> {
        fs::read(self.dir.join(name))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.dir.join(from), self.dir.join(to))
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.dir.join(name))
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            // The lock file belongs to this handle, not to the engine.
            match entry?.file_name().into_string() {
                Ok(name) if name != LOCK => names.push(name),
                _ => {}
            }
        }
        names.sort();
        Ok(names)
    }

    fn exists(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }

    fn sync_dir(&self) -> io::Result<()> {
        // Windows has no way to fsync a directory handle; the rename itself is journaled there.
        #[cfg(unix)]
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}

// ------------------------------------------------------------------ the simulation

struct Inode {
    data: Vec<u8>,
    synced: usize,
}

/// A directory change that has not been made durable yet.
enum DirOp {
    Link(String, u64),
    Rename(String, String),
    Unlink(String),
}

struct SimState {
    inodes: HashMap<u64, Inode>,
    next_inode: u64,
    current: BTreeMap<String, u64>,
    durable: BTreeMap<String, u64>,
    pending: Vec<DirOp>,
    rng: u64,
    budget: Option<u64>,
    crashed: bool,
    torn_writes: bool,
    ignore_file_sync: bool,
    ignore_dir_sync: bool,
    operations: u64,
}

impl SimState {
    fn random(&mut self, bound: usize) -> usize {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng % bound.max(1) as u64) as usize
    }

    /// Count one storage operation. Fails once the armed crash point is reached.
    fn step(&mut self) -> io::Result<()> {
        if self.crashed {
            return Err(power_lost());
        }
        self.operations += 1;
        if let Some(left) = self.budget {
            if left == 0 {
                self.crashed = true;
                return Err(power_lost());
            }
            self.budget = Some(left - 1);
        }
        Ok(())
    }
}

fn power_lost() -> io::Error {
    io::Error::other("simulated power loss")
}

fn missing(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("{name} does not exist"))
}

/// An in-memory file system that models what a power cut destroys.
#[derive(Clone)]
pub struct SimFs {
    state: Arc<Mutex<SimState>>,
}

impl SimFs {
    pub fn new(seed: u64) -> SimFs {
        SimFs {
            state: Arc::new(Mutex::new(SimState {
                inodes: HashMap::new(),
                next_inode: 1,
                current: BTreeMap::new(),
                durable: BTreeMap::new(),
                pending: Vec::new(),
                rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
                budget: None,
                crashed: false,
                torn_writes: true,
                ignore_file_sync: false,
                ignore_dir_sync: false,
                operations: 0,
            })),
        }
    }

    /// Whether a random prefix of unsynced data and of unsynced directory changes
    /// survives a crash. On by default. When off, a crash loses all of it.
    pub fn set_torn_writes(&self, on: bool) {
        self.state.lock().unwrap().torn_writes = on;
    }

    /// Make the disk lie: file syncs report success and do nothing.
    pub fn set_ignore_file_sync(&self, on: bool) {
        self.state.lock().unwrap().ignore_file_sync = on;
    }

    /// Make the disk lie: directory syncs report success and do nothing.
    pub fn set_ignore_dir_sync(&self, on: bool) {
        self.state.lock().unwrap().ignore_dir_sync = on;
    }

    /// True between an armed crash firing and `crash()` being called.
    pub fn crashed(&self) -> bool {
        self.state.lock().unwrap().crashed
    }

    /// Arm a crash: the storage operation `operations` from now fails, and so does every one after it.
    pub fn crash_after(&self, operations: u64) {
        self.state.lock().unwrap().budget = Some(operations);
    }

    pub fn disarm(&self) {
        self.state.lock().unwrap().budget = None;
    }

    /// Storage operations performed so far.
    pub fn operations(&self) -> u64 {
        self.state.lock().unwrap().operations
    }

    /// Cut the power, then bring the disk back with whatever survived.
    pub fn crash(&self) {
        let mut s = self.state.lock().unwrap();
        let pending = std::mem::take(&mut s.pending);
        let survivors = if s.torn_writes { s.random(pending.len() + 1) } else { 0 };
        for op in pending.into_iter().take(survivors) {
            match op {
                DirOp::Link(name, id) => {
                    s.durable.insert(name, id);
                }
                DirOp::Rename(from, to) => {
                    if let Some(id) = s.durable.remove(&from) {
                        s.durable.insert(to, id);
                    }
                }
                DirOp::Unlink(name) => {
                    s.durable.remove(&name);
                }
            }
        }
        s.current = s.durable.clone();
        let live: HashSet<u64> = s.current.values().copied().collect();
        s.inodes.retain(|id, _| live.contains(id));
        let torn = s.torn_writes;
        let mut ids: Vec<u64> = s.inodes.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let (len, synced) = {
                let inode = &s.inodes[&id];
                (inode.data.len(), inode.synced)
            };
            let keep = if torn && len > synced { s.random(len - synced + 1) } else { 0 };
            // One time in three the part that survived is not even intact: a bit in it is wrong.
            let damage = if keep > 0 && s.random(3) == 0 { Some((synced + s.random(keep), s.random(8))) } else { None };
            let inode = s.inodes.get_mut(&id).unwrap();
            inode.data.truncate(synced + keep);
            if let Some((at, bit)) = damage {
                inode.data[at] ^= 1 << bit;
            }
            inode.synced = inode.data.len();
        }
        s.crashed = false;
        s.budget = None;
    }

    /// Flip one bit somewhere in a file, to test that corruption is detected.
    pub fn corrupt(&self, name: &str, offset: usize) -> bool {
        let mut s = self.state.lock().unwrap();
        let Some(&id) = s.current.get(name) else {
            return false;
        };
        match s.inodes.get_mut(&id).and_then(|inode| inode.data.get_mut(offset)) {
            Some(byte) => {
                *byte ^= 0x40;
                true
            }
            None => false,
        }
    }

    pub fn file_len(&self, name: &str) -> Option<usize> {
        let s = self.state.lock().unwrap();
        s.current.get(name).and_then(|id| s.inodes.get(id)).map(|inode| inode.data.len())
    }
}

struct SimWritable {
    state: Arc<Mutex<SimState>>,
    inode: u64,
}

impl WritableFile for SimWritable {
    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        if let Err(err) = s.step() {
            // The write was in flight when the power went: some prefix of it may have landed.
            let landed = s.random(data.len() + 1);
            if let Some(inode) = s.inodes.get_mut(&self.inode) {
                inode.data.extend_from_slice(&data[..landed]);
            }
            return Err(err);
        }
        match s.inodes.get_mut(&self.inode) {
            Some(inode) => {
                inode.data.extend_from_slice(data);
                Ok(())
            }
            None => Err(missing("the file")),
        }
    }

    fn sync(&mut self) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        s.step()?;
        let lying = s.ignore_file_sync;
        match s.inodes.get_mut(&self.inode) {
            Some(inode) => {
                if !lying {
                    inode.synced = inode.data.len();
                }
                Ok(())
            }
            None => Err(missing("the file")),
        }
    }
}

struct SimReadable {
    state: Arc<Mutex<SimState>>,
    inode: u64,
}

impl RandomAccessFile for SimReadable {
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let s = self.state.lock().unwrap();
        let inode = s.inodes.get(&self.inode).ok_or_else(|| missing("the file"))?;
        let start = offset as usize;
        let end = start.checked_add(len).filter(|&end| end <= inode.data.len());
        match end {
            Some(end) => Ok(inode.data[start..end].to_vec()),
            None => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end of the file")),
        }
    }

    fn size(&self) -> io::Result<u64> {
        let s = self.state.lock().unwrap();
        s.inodes.get(&self.inode).map(|inode| inode.data.len() as u64).ok_or_else(|| missing("the file"))
    }
}

impl Fs for SimFs {
    fn create(&self, name: &str) -> io::Result<Box<dyn WritableFile>> {
        let mut s = self.state.lock().unwrap();
        s.step()?;
        let id = s.next_inode;
        s.next_inode += 1;
        s.inodes.insert(id, Inode { data: Vec::new(), synced: 0 });
        s.current.insert(name.to_string(), id);
        s.pending.push(DirOp::Link(name.to_string(), id));
        Ok(Box::new(SimWritable { state: self.state.clone(), inode: id }))
    }

    fn open(&self, name: &str) -> io::Result<Arc<dyn RandomAccessFile>> {
        let s = self.state.lock().unwrap();
        if s.crashed {
            return Err(power_lost());
        }
        let id = *s.current.get(name).ok_or_else(|| missing(name))?;
        Ok(Arc::new(SimReadable { state: self.state.clone(), inode: id }))
    }

    fn read_all(&self, name: &str) -> io::Result<Vec<u8>> {
        let s = self.state.lock().unwrap();
        if s.crashed {
            return Err(power_lost());
        }
        let id = s.current.get(name).ok_or_else(|| missing(name))?;
        Ok(s.inodes[id].data.clone())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        s.step()?;
        let id = s.current.remove(from).ok_or_else(|| missing(from))?;
        s.current.insert(to.to_string(), id);
        s.pending.push(DirOp::Rename(from.to_string(), to.to_string()));
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        s.step()?;
        s.current.remove(name).ok_or_else(|| missing(name))?;
        s.pending.push(DirOp::Unlink(name.to_string()));
        Ok(())
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let s = self.state.lock().unwrap();
        if s.crashed {
            return Err(power_lost());
        }
        Ok(s.current.keys().cloned().collect())
    }

    fn exists(&self, name: &str) -> bool {
        self.state.lock().unwrap().current.contains_key(name)
    }

    fn sync_dir(&self) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        s.step()?;
        if !s.ignore_dir_sync {
            s.durable = s.current.clone();
            s.pending.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(fs: &SimFs, name: &str, data: &[u8], sync: bool) {
        let mut file = fs.create(name).unwrap();
        file.append(data).unwrap();
        if sync {
            file.sync().unwrap();
        }
    }

    #[test]
    fn synced_data_in_a_synced_directory_survives() {
        let fs = SimFs::new(1);
        write(&fs, "a", b"hello", true);
        fs.sync_dir().unwrap();
        fs.crash();
        assert_eq!(fs.read_all("a").unwrap(), b"hello");
    }

    #[test]
    fn a_file_whose_name_was_never_synced_disappears() {
        let fs = SimFs::new(1);
        fs.set_torn_writes(false);
        write(&fs, "a", b"hello", true);
        fs.crash();
        assert!(!fs.exists("a"));
    }

    #[test]
    fn unsynced_bytes_are_lost_without_torn_writes() {
        let fs = SimFs::new(1);
        fs.set_torn_writes(false);
        let mut file = fs.create("a").unwrap();
        file.append(b"durable").unwrap();
        file.sync().unwrap();
        fs.sync_dir().unwrap();
        file.append(b" volatile").unwrap();
        fs.crash();
        assert_eq!(fs.read_all("a").unwrap(), b"durable");
    }

    #[test]
    fn torn_writes_keep_a_possibly_damaged_prefix_of_the_unsynced_tail() {
        let mut lengths = HashSet::new();
        let mut damaged = 0;
        for seed in 0..60 {
            let fs = SimFs::new(seed);
            let mut file = fs.create("a").unwrap();
            file.append(b"base").unwrap();
            file.sync().unwrap();
            fs.sync_dir().unwrap();
            file.append(b"0123456789").unwrap();
            fs.crash();
            let data = fs.read_all("a").unwrap();
            assert!(data.starts_with(b"base"), "synced bytes must survive untouched");
            let wrong_bits: u32 = data.iter().zip(b"base0123456789").map(|(got, want)| (got ^ want).count_ones()).sum();
            assert!(data.len() <= 14 && wrong_bits <= 1, "seed {seed}: {data:?}");
            damaged += wrong_bits;
            lengths.insert(data.len());
        }
        assert!(lengths.len() > 5, "torn lengths did not vary: {lengths:?}");
        assert!(damaged > 0, "some surviving tails should come back damaged");
    }

    #[test]
    fn an_unsynced_rename_is_undone() {
        let fs = SimFs::new(1);
        fs.set_torn_writes(false);
        write(&fs, "old", b"1", true);
        fs.sync_dir().unwrap();
        write(&fs, "tmp", b"2", true);
        fs.rename("tmp", "old").unwrap();
        assert_eq!(fs.read_all("old").unwrap(), b"2");
        fs.crash();
        assert_eq!(fs.read_all("old").unwrap(), b"1");
        assert!(!fs.exists("tmp"));
    }

    #[test]
    fn an_unsynced_remove_is_undone() {
        let fs = SimFs::new(1);
        fs.set_torn_writes(false);
        write(&fs, "a", b"1", true);
        fs.sync_dir().unwrap();
        fs.remove("a").unwrap();
        assert!(!fs.exists("a"));
        fs.crash();
        assert!(fs.exists("a"));
    }

    #[test]
    fn a_prefix_of_unsynced_directory_changes_can_survive() {
        // Three changes are pending. Any prefix of them may be on disk after the crash,
        // but never a later change without the earlier ones.
        let mut outcomes = HashSet::new();
        for seed in 0..60 {
            let fs = SimFs::new(seed);
            write(&fs, "base", b"0", true);
            fs.sync_dir().unwrap();
            write(&fs, "a", b"1", true);
            fs.rename("a", "b").unwrap();
            fs.remove("base").unwrap();
            fs.crash();
            outcomes.insert(fs.list().unwrap());
        }
        let name = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let allowed = [name(&["base"]), name(&["a", "base"]), name(&["b", "base"]), name(&["b"])];
        assert!(outcomes.iter().all(|found| allowed.contains(found)), "impossible state: {outcomes:?}");
        assert_eq!(outcomes.len(), allowed.len(), "some survivable states never came up: {outcomes:?}");
    }

    #[test]
    fn a_lying_disk_loses_what_it_claimed_to_sync() {
        let fs = SimFs::new(1);
        fs.set_torn_writes(false);
        fs.set_ignore_file_sync(true);
        write(&fs, "a", b"hello", true);
        fs.sync_dir().unwrap();
        fs.crash();
        assert_eq!(fs.read_all("a").unwrap(), b"");

        let fs = SimFs::new(1);
        fs.set_torn_writes(false);
        fs.set_ignore_dir_sync(true);
        write(&fs, "a", b"hello", true);
        fs.sync_dir().unwrap();
        fs.crash();
        assert!(!fs.exists("a"));
    }

    #[test]
    fn an_armed_crash_fails_that_operation_and_all_later_ones() {
        let fs = SimFs::new(1);
        fs.crash_after(2);
        let mut file = fs.create("a").unwrap(); // operation 1
        file.append(b"x").unwrap(); // operation 2
        assert!(file.append(b"y").is_err()); // operation 3: the crash
        assert!(file.sync().is_err());
        assert!(fs.sync_dir().is_err());
        assert!(fs.read_all("a").is_err());
        assert!(fs.crashed());
        fs.set_torn_writes(false);
        fs.crash();
        assert!(!fs.crashed());
        assert!(fs.list().unwrap().is_empty());
        assert!(fs.create("b").is_ok());
    }

    #[test]
    fn real_fs_round_trips_through_a_temp_directory() {
        let dir = std::env::temp_dir().join(format!("forge-db-fs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let real = RealFs::new(&dir).unwrap();
        let mut file = real.create("a.tmp").unwrap();
        file.append(b"hello ").unwrap();
        file.append(b"world").unwrap();
        file.sync().unwrap();
        real.rename("a.tmp", "a").unwrap();
        real.sync_dir().unwrap();
        assert_eq!(real.list().unwrap(), vec!["a".to_string()]);
        assert_eq!(real.read_all("a").unwrap(), b"hello world");
        let handle = real.open("a").unwrap();
        assert_eq!(handle.size().unwrap(), 11);
        assert_eq!(handle.read_at(6, 5).unwrap(), b"world");
        assert!(handle.read_at(8, 10).is_err());
        real.remove("a").unwrap();
        assert!(!real.exists("a"));
        drop(real); // Windows will not delete the lock file while it is held
        fs::remove_dir_all(&dir).unwrap();
    }
}
