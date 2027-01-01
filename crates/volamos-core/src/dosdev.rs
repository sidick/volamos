//! Volumes held on disk images, as `dos.library` sees them (issue #461).
//!
//! # Where this sits
//!
//! Every other volume in this runtime is a host directory, and
//! [`crate::dosfile`], [`crate::doslock`] and [`crate::vfs`] work in host
//! paths. A volume made from a disk image has none: its files are blocks of
//! a filesystem that [`crate::ffsvol::FfsVolume`] reads and writes. Rather
//! than rewrite the host-path layer around an abstraction both could
//! share, a device volume is handled beside it: each `dos.library` entry
//! point that takes a name or a lock first asks this module whether the
//! name or lock is a device volume's, and if so the call is turned into the
//! DosPacket the filesystem service executes and nothing else of the
//! host-path code runs.
//!
//! # Names, locks, files
//!
//! - A name is a device volume's when it starts with `NAME:` for a mounted
//!   volume, or has no volume part and the current directory is on one
//!   ([`DeviceState::cwd`]). A lock-relative name (the packet-level
//!   `LOCATE_OBJECT`) reaches here as the text
//!   [`crate::dosfile::DosState::combine_lock_path`] makes of the lock's
//!   path and the name, which the service's path walker reads the same way.
//! - A device lock is an ordinary guest `struct FileLock` made by
//!   [`DosState::new_lock`] (so it has the `fl_Task` port, shows in
//!   `NameFromLock` and is freed by `UnLock`), with an empty host path, and
//!   a [`DevLock`] beside it in [`DeviceState::locks`] naming the volume
//!   and the service's own handle. Its host path is one no host object can
//!   have ([`device_lock_host_path`]).
//! - A device file is a `struct FileHandle` made like any other, with a
//!   [`crate::dosfile::HostHandle::Device`] behind it.
//!
//! # The packet seam
//!
//! The service takes names, buffers and `FileInfoBlock`s from guest
//! memory, and a call from here has the guest's memory but not the service's
//! idea of an address in it. [`Scratch`] is a small memory of its own that
//! holds the one name, the `FileInfoBlock`, the `InfoData` or the data buffer
//! a call needs, and results are copied out of it. Nothing the guest
//! passes is trusted further than that copy. The service writes
//! `fib_FileName` and `fib_Comment` as BSTRs, as a filesystem handler does,
//! and `dos.library` turns them into C strings on the way out; so does
//! [`fib_out`].
//!
//! # Links
//!
//! A hard link is the object it names: the filesystem service resolves it
//! while walking a path, so `Lock`, `Open` and the rest see the target (a
//! listing still shows the link as one, under its own name). A soft link's
//! stored path is followed the same way, from the link's directory, from the
//! volume root (`:path`) or when it spells out this volume's own name or label
//! (`DH0:Tools/x`); a soft link to another volume or an assign is "object not
//! found", because the service can't reach anything outside its own disk, and
//! a chain of more than 16 links ends in `ERROR_TOO_MANY_LEVELS`. `MakeLink`
//! (hard needs both ends on the one volume) and `ReadLink` go to the service
//! as `ACTION_MAKE_LINK` and `ACTION_READ_LINK`. `DeleteFile` and `Rename`
//! act on the link itself, as they do on a real disk.
//!
//! # Calls that do not come here
//!
//! Not every `dos.library` entry point asks this module first:
//! `GetDeviceProc` and the notification calls, among others, still know only
//! host paths.
//! None of them may quietly answer for a host directory when asked about a
//! device volume, so two things make them fail instead, with
//! `ERROR_ACTION_NOT_KNOWN`, as a handler does for a packet it does not
//! implement:
//!
//! - [`crate::vfs::Vfs`] is told the device volumes' names and whether the
//!   current directory is on one ([`DosState::dev_sync_vfs`]), and refuses
//!   to resolve a name that is on one. Without that a relative name would
//!   resolve against the host directory the process was in before
//!   `CurrentDir` took it onto the image.
//! - A device lock's host path is [`device_lock_host_path`], which every
//!   host filesystem call refuses, so code that goes from a lock straight
//!   to the host fails as well.
//!
//! For the same reason a device volume may not take the name of a host
//! volume or assign ([`DosState::mount_device_volume`]): the calls above
//! would go on reaching the host one under the same name.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::dosfile::{DosState, HostHandle, MODE_NEWFILE, MODE_OLDFILE, MODE_READWRITE};
use crate::doslock::{ERROR_NO_MORE_ENTRIES, SHARED_LOCK};
use crate::dosnotify::{Links, Place};
use crate::dospattern::ERROR_LINE_TOO_LONG;
use crate::ffsvol::{DOSFALSE, DOSTRUE, FfsVolume, GuestMemory, PacketBackend, action, err};
use crate::guestmem::{GuestHeap, addr_from_bptr};
use crate::memory::AddressSpace;

/// A volume shared between a runtime and the nested ones its `System()` and
/// `Execute()` calls start: they have their own guest memory but one disk,
/// and the service's handles are plain numbers, so they can share it.
pub type SharedVolume = Rc<RefCell<FfsVolume>>;

/// One mounted device volume.
#[derive(Clone)]
pub struct DeviceVolume {
    /// The name it is reached by, without the colon.
    pub name: String,
    pub vol: SharedVolume,
}

/// The service's lock behind a guest `FileLock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DevLock {
    pub vol: usize,
    pub handle: u32,
}

/// Device-volume state of one runtime; part of [`DosState`].
#[derive(Default)]
pub struct DeviceState {
    pub(crate) volumes: Vec<DeviceVolume>,
    /// Guest `FileLock` address -> the service's lock.
    pub(crate) locks: HashMap<u32, DevLock>,
    /// The current directory, when it is on a device volume. The handle is
    /// the runtime's own copy, so the guest unlocking the lock it passed to
    /// `CurrentDir` does not pull it out from under the process.
    pub(crate) cwd: Option<DevLock>,
    /// `PROGDIR:`, when the running program is on a device volume: the
    /// runtime's own lock on its directory.
    pub(crate) progdir: Option<DevLock>,
}

/// The one-call memory a packet is built in; see the module docs.
struct Scratch(Vec<u8>);

/// Where in a [`Scratch`] each thing lives. All 4-aligned, because a BPTR is
/// an address over 4.
const NAME_AT: u32 = 0;
/// A second string: the new name of a `Rename`, the comment of a `SetComment`.
const NAME2_AT: u32 = 0x100;
const NAME_MAX: usize = 255;
const FIB_AT: u32 = 0x200;
const FIB_LEN: u32 = 260;
const INFO_AT: u32 = 0x308;
const INFO_LEN: u32 = 36;
const DATE_AT: u32 = 0x330;
const DATA_AT: u32 = 0x340;
/// The most one packet moves: a larger `Read` or `Write` is several of
/// them, so the [`Scratch`] for one stays a bounded size. Small under test,
/// so that a file the test volume has room for takes several.
const MAX_TRANSFER: usize = if cfg!(test) { 4096 } else { 1 << 20 };
/// The most entries one directory listing takes.
const MAX_DIR_ENTRIES: usize = 1 << 20;

/// The host path of a device lock. A device volume's objects have no host
/// path, and code that takes a lock's and goes to the host with it must
/// fail, not find something: an empty path would do that only until a name
/// was joined to it, which makes a path relative to the host process's own
/// directory. A NUL is in no host path, and every host filesystem call
/// refuses a path with one in it, whatever is joined to it.
fn in_directory(directory: &str, rest: &str) -> String {
    if rest.is_empty() || directory.ends_with([':', '/']) {
        format!("{directory}{rest}")
    } else {
        format!("{directory}/{rest}")
    }
}

/// How many assigns may lead from one to the next.
const MAX_ASSIGNS: usize = 8;

fn device_lock_host_path() -> std::path::PathBuf {
    std::path::PathBuf::from("\0volamos-device-volume")
}

/// Whether two Latin-1 names are the same ignoring case, as AmigaDOS compares
/// them: the international rules fold the accented letters too (`0xC0..=0xDE`
/// but `0xD7`, to the letter 32 above it).
fn latin1_eq_ignore_case(a: &[u8], b: &[u8]) -> bool {
    fn fold(c: u8) -> u8 {
        match c {
            b'A'..=b'Z' => c + 32,
            0xC0..=0xDE if c != 0xD7 => c + 32,
            _ => c,
        }
    }
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| fold(x) == fold(y))
}

/// The result of a packet that answers `DOSTRUE` or fails with `res2`.
fn done((res1, res2): (u32, u32)) -> Result<(), i32> {
    if res1 == DOSTRUE {
        Ok(())
    } else {
        Err(res2 as i32)
    }
}

impl Scratch {
    fn new(data_len: usize) -> Self {
        Self(vec![0; DATA_AT as usize + data_len])
    }

    fn put_name(&mut self, name: &[u8]) -> Result<u32, i32> {
        self.put_bstr(NAME_AT, name)
    }

    fn put_name2(&mut self, name: &[u8]) -> Result<u32, i32> {
        self.put_bstr(NAME2_AT, name)
    }

    /// A BSTR at `at`, as the BPTR that names it.
    fn put_bstr(&mut self, at: u32, text: &[u8]) -> Result<u32, i32> {
        if text.len() > NAME_MAX {
            return Err(ERROR_LINE_TOO_LONG);
        }
        self.0[at as usize] = text.len() as u8;
        self.0[at as usize + 1..at as usize + 1 + text.len()].copy_from_slice(text);
        Ok(at / 4)
    }
}

impl GuestMemory for Scratch {
    fn is_mapped(&self, addr: u32, len: u32) -> bool {
        addr.checked_add(len)
            .is_some_and(|end| end as usize <= self.0.len())
    }
    fn read_bytes(&self, addr: u32, len: u32) -> Option<Vec<u8>> {
        GuestMemory::is_mapped(self, addr, len)
            .then(|| self.0[addr as usize..(addr + len) as usize].to_vec())
    }
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> bool {
        let ok = GuestMemory::is_mapped(self, addr, data.len() as u32);
        if ok {
            self.0[addr as usize..addr as usize + data.len()].copy_from_slice(data);
        }
        ok
    }
}

/// A name from the disk as text. Names on an Amiga disk are Latin-1: each
/// byte is the character of that number, which a lossy UTF-8 reading would
/// turn into U+FFFD (and the name could not be looked up again).
pub(crate) fn latin1_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// The Latin-1 letters Unicode also spells as a base letter and a combining
/// mark: the mark, the bases it goes on, and the letters they make. These are
/// all the canonical decompositions in U+00C0..=U+00FF (UnicodeData.txt, field
/// 5; the list is the one Python's `unicodedata.normalize("NFD", ...)` gives
/// for that range). `\u{178}`, the capital of `\u{ff}`, is not in Latin-1.
const LATIN1_COMPOSITIONS: &[(char, &str, &str)] = &[
    (
        '\u{300}',
        "AEIOUaeiou",
        "\u{c0}\u{c8}\u{cc}\u{d2}\u{d9}\u{e0}\u{e8}\u{ec}\u{f2}\u{f9}",
    ),
    (
        '\u{301}',
        "AEIOUYaeiouy",
        "\u{c1}\u{c9}\u{cd}\u{d3}\u{da}\u{dd}\u{e1}\u{e9}\u{ed}\u{f3}\u{fa}\u{fd}",
    ),
    (
        '\u{302}',
        "AEIOUaeiou",
        "\u{c2}\u{ca}\u{ce}\u{d4}\u{db}\u{e2}\u{ea}\u{ee}\u{f4}\u{fb}",
    ),
    ('\u{303}', "ANOano", "\u{c3}\u{d1}\u{d5}\u{e3}\u{f1}\u{f5}"),
    (
        '\u{308}',
        "AEIOUaeiouy",
        "\u{c4}\u{cb}\u{cf}\u{d6}\u{dc}\u{e4}\u{eb}\u{ef}\u{f6}\u{fc}\u{ff}",
    ),
    ('\u{30a}', "Aa", "\u{c5}\u{e5}"),
    ('\u{327}', "Cc", "\u{c7}\u{e7}"),
];

/// The Latin-1 letter `base` and the combining `mark` after it make, if any.
fn latin1_composed(base: char, mark: char) -> Option<char> {
    let (_, bases, composed) = LATIN1_COMPOSITIONS.iter().find(|(m, _, _)| *m == mark)?;
    composed.chars().nth(bases.chars().position(|b| b == base)?)
}

/// `text` with each base letter and combining mark that make a Latin-1 letter
/// as that letter: a macOS host commonly lists its names decomposed, `n` and
/// U+0303 for `\u{f1}`, and a name copied from a host volume reaches a device
/// volume spelled that way (issue #529). A mark joins the one letter before
/// it; anything else is left as it is. Text with no mark in it, which is every
/// name read off a disk, is returned untouched.
pub(crate) fn compose_latin1(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(|c| LATIN1_COMPOSITIONS.iter().any(|(m, _, _)| *m == c)) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    // The last character, while a mark after it could still join it.
    let mut base: Option<char> = None;
    for c in text.chars() {
        if let Some(composed) = base.and_then(|b| latin1_composed(b, c)) {
            out.pop();
            out.push(composed);
            base = None;
        } else {
            out.push(c);
            base = Some(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// A name as the disk spells it, a decomposed letter as its one Latin-1
/// character ([`compose_latin1`]). Text with a character beyond Latin-1 can't
/// be a name on the disk, and is passed as UTF-8 so that the lookup fails
/// cleanly rather than finding the wrong file.
pub(crate) fn latin1_bytes(text: &str) -> Vec<u8> {
    compose_latin1(text)
        .chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect::<Option<Vec<u8>>>()
        .unwrap_or_else(|| text.as_bytes().to_vec())
}

/// One entry of a directory on a device volume, from its `FileInfoBlock`.
#[derive(Debug, Clone)]
pub(crate) struct DevEntry {
    /// The name as text (Latin-1, see [`latin1_string`]).
    pub name: String,
    pub is_dir: bool,
    pub size: u32,
    pub protection: u32,
    /// Days, minutes and ticks since 1-Jan-1978.
    pub date: (u32, u32, u32),
    pub comment: Vec<u8>,
    /// The user id over the group id.
    pub owner: u32,
}

fn fib_u32(s: &Scratch, at: usize) -> u32 {
    let at = FIB_AT as usize + at;
    u32::from_be_bytes(s.0[at..at + 4].try_into().expect("four bytes"))
}

/// A BSTR in the `FileInfoBlock` at `at`, capped at `cap` bytes.
fn fib_bstr(s: &Scratch, at: usize, cap: usize) -> &[u8] {
    let at = FIB_AT as usize + at;
    let len = (s.0[at] as usize).min(cap);
    &s.0[at + 1..at + 1 + len]
}

fn dev_entry_of(s: &Scratch) -> DevEntry {
    DevEntry {
        name: latin1_string(fib_bstr(s, 8, 107)),
        is_dir: fib_entry_type(s) > 0,
        size: fib_u32(s, 124),
        protection: fib_u32(s, 116),
        date: (fib_u32(s, 132), fib_u32(s, 136), fib_u32(s, 140)),
        comment: fib_bstr(s, 144, 79).to_vec(),
        owner: fib_u32(s, 224),
    }
}

/// `fib_DirEntryType` of the `FileInfoBlock` a call left in `s`: above zero
/// for a directory.
fn fib_entry_type(s: &Scratch) -> i32 {
    let at = FIB_AT as usize + 4;
    i32::from_be_bytes(s.0[at..at + 4].try_into().expect("four bytes"))
}

/// Copies the service's `FileInfoBlock` out to the guest, turning the two
/// BSTRs (`fib_FileName` at 8, `fib_Comment` at 144) into C strings.
fn fib_out(mem: &mut dyn AddressSpace, fib_addr: u32, scratch: &Scratch) {
    let mut fib = scratch.0[FIB_AT as usize..(FIB_AT + FIB_LEN) as usize].to_vec();
    for (at, cap) in [(8usize, 108usize), (144, 80)] {
        let len = (fib[at] as usize).min(cap - 1);
        fib.copy_within(at + 1..at + 1 + len, at);
        fib[at + len] = 0;
    }
    for (i, b) in fib.iter().enumerate() {
        mem.write_u8(fib_addr.wrapping_add(i as u32), *b);
    }
}

impl DosState {
    /// Whether a disk can be mounted as `NAME:`, or why not.
    pub(crate) fn check_mount_name(&self, name: &str) -> Result<(), String> {
        if self
            .dev
            .volumes
            .iter()
            .any(|v| v.name.eq_ignore_ascii_case(name))
        {
            return Err(format!("{name}: is already mounted"));
        }
        if self.handlers.has_mounted(name) {
            return Err(format!("{name}: is already mounted, with a handler"));
        }
        if self.vfs.as_ref().is_some_and(|vfs| vfs.claims_name(name)) {
            return Err(format!(
                "{name}: is already a volume or assign; mount the disk under another name"
            ));
        }
        Ok(())
    }

    /// Mounts `vol` as `NAME:`. A name already mounted is an error, and so
    /// is the name of a host volume or assign (see the module docs' "Calls
    /// that do not come here"). The host names are those of the `Vfs` set
    /// when this is called, so volumes are mounted after it is.
    pub fn mount_device_volume(&mut self, name: &str, vol: SharedVolume) -> Result<(), String> {
        self.check_mount_name(name)?;
        vol.borrow_mut().set_mount_name(name);
        self.dev.volumes.push(DeviceVolume {
            name: name.to_string(),
            vol,
        });
        self.dev_sync_vfs();
        Ok(())
    }

    /// Tells the `Vfs` which names are device volumes and whether the
    /// current directory is on one; see the module docs' "Calls that do
    /// not come here". Called whenever either changes, and when the `Vfs`
    /// itself is replaced.
    pub(crate) fn dev_sync_vfs(&mut self) {
        let mut names: Vec<String> = self.dev.volumes.iter().map(|v| v.name.clone()).collect();
        // The labels the disks carry are names too (see `dev_volume_named`),
        // unless the host has the name.
        if let Some(vfs) = self.vfs.as_ref() {
            for v in &self.dev.volumes {
                let Ok(mut vol) = v.vol.try_borrow_mut() else {
                    continue;
                };
                let label = latin1_string(&vol.name());
                if !label.is_empty()
                    && !names.iter().any(|n| n.eq_ignore_ascii_case(&label))
                    && !vfs.claims_name(&label)
                {
                    names.push(label);
                }
            }
        }
        let cwd_on_device = self.dev.cwd.is_some();
        if let Some(vfs) = self.vfs.as_mut() {
            vfs.set_device_volumes(names, cwd_on_device);
        }
    }

    /// Sets or clears the device current directory. The lock it replaces
    /// is the caller's to free.
    pub(crate) fn dev_set_cwd(&mut self, cwd: Option<DevLock>) -> Option<DevLock> {
        let old = std::mem::replace(&mut self.dev.cwd, cwd);
        self.dev_sync_vfs();
        old
    }

    /// The volumes mounted, for a nested runtime to be given the same ones.
    pub fn device_volumes(&self) -> Vec<DeviceVolume> {
        self.dev.volumes.clone()
    }

    fn dev_call(
        &self,
        vol: usize,
        action: u32,
        args: [u32; 7],
        scratch: &mut Scratch,
    ) -> (u32, u32) {
        let v = self.dev.volumes[vol].vol.clone();
        v.borrow_mut().execute(action, args, scratch)
    }

    /// The device volume a volume name (no colon) reaches: the name it was
    /// mounted under, or failing that the label the disk carries (what
    /// `Relabel` changes), as `DH0:` and `Work:` both name a hard disk on an
    /// Amiga. A host volume or an assign of that name comes first, so a disk
    /// can't take a name the user has given something else.
    fn dev_volume_named(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        if let Some(idx) = self
            .dev
            .volumes
            .iter()
            .position(|v| v.name.eq_ignore_ascii_case(name))
        {
            return Some(idx);
        }
        if self.vfs.as_ref().is_some_and(|vfs| vfs.claims_name(name)) {
            return None;
        }
        let wanted = latin1_bytes(name);
        self.dev.volumes.iter().position(|v| {
            v.vol
                .try_borrow_mut()
                .is_ok_and(|mut vol| latin1_eq_ignore_case(&vol.name(), &wanted))
        })
    }

    /// Whether `name` (no colon) is a volume or assign of the runtime's own.
    pub(crate) fn has_volume(&self, name: &str) -> bool {
        self.dev_volume_named(name).is_some()
            || self.vfs.as_ref().is_some_and(|vfs| vfs.claims_name(name))
    }

    /// Which device volume `name` is on, the service lock it is relative to
    /// (`0`, the root, for a `NAME:` name) and the part the service reads.
    fn dev_target(&self, name: &str) -> Option<(usize, u32, String)> {
        if let Some((vol, rest)) = name.split_once(':') {
            // `PROGDIR:` is the directory of a program run from a volume
            // held in a disk image.
            if vol.eq_ignore_ascii_case("PROGDIR")
                && let Some(dir) = self.dev.progdir
            {
                return Some((dir.vol, dir.handle, rest.to_string()));
            }
            // `:name` is the root of the current volume.
            if vol.is_empty() {
                let cwd = self.dev.cwd?;
                return Some((cwd.vol, 0, rest.to_string()));
            }
            let Some(idx) = self.dev_volume_named(vol) else {
                // An assign onto a volume held in a disk image (`C:` for
                // `DH0:C`) goes where its target does.
                let through = self.dev_through_assign(vol, rest)?;
                return self.dev_target(&through);
            };
            return Some((idx, 0, rest.to_string()));
        }
        let cwd = self.dev.cwd?;
        Some((cwd.vol, cwd.handle, name.to_string()))
    }

    /// [`Self::dev_target`] for a call that makes a new object or doesn't
    /// search: an assign with several directories leads to its first.
    fn dev_first_target(&self, name: &str) -> Option<(usize, u32, String)> {
        match name.split_once(':') {
            Some((assign, rest))
                if !assign.is_empty() && !assign.eq_ignore_ascii_case("PROGDIR") =>
            {
                self.dev_target(&self.dev_assigned(assign, rest, false, 0)?)
            }
            _ => self.dev_target(name),
        }
    }

    /// `name:rest` where `name` is an assign (not a host volume) that leads,
    /// through any further assigns, onto a volume held in a disk image: the same
    /// path spelled on that volume (`C:foo` with `C:` assigned to `DH0:C` is
    /// `DH0:C/foo`). `None` otherwise, which is every assign onto a host
    /// directory.
    ///
    /// Of an assign with several directories it is the first that has the
    /// object, on an image or the host, or the first one if none has.
    fn dev_through_assign(&self, name: &str, rest: &str) -> Option<String> {
        self.dev_assigned(name, rest, true, 0)
    }

    fn dev_assigned(&self, name: &str, rest: &str, search: bool, depth: usize) -> Option<String> {
        if self.dev.volumes.is_empty() || depth > MAX_ASSIGNS {
            return None;
        }
        if self.dev_volume_named(name).is_some() {
            return Some(format!("{name}:{rest}"));
        }
        let vfs = self.vfs.as_ref()?;
        if vfs.find_volume(name).is_some() {
            return None;
        }
        let targets = vfs.assign_target_list(name)?;
        if vfs.path_assign_is_late(name) == Some(true)
            && let Some((next, rest)) = targets.first().and_then(|target| target.split_once(':'))
            && let Some(path) = self.dev_assigned(next, rest, search, depth + 1)
            && self.dev_has(&path)
            && let Some(directory) = self.dev_canonical_name(&path)
        {
            vfs.bind_assign(name, directory);
        }
        let several = targets.len() > 1;
        let mut first = None;
        for (i, target) in targets.iter().enumerate() {
            let joined = in_directory(target, rest);
            let on_image = joined
                .split_once(':')
                .and_then(|(next, rest)| self.dev_assigned(next, rest, search, depth + 1));
            if i == 0 {
                first.clone_from(&on_image);
                if !several || !search {
                    break;
                }
            }
            match on_image {
                Some(path) if self.dev_has(&path) => return Some(path),
                None if vfs
                    .resolve(&joined, crate::vfs::ResolveMode::MustExist)
                    .is_ok() =>
                {
                    return None;
                }
                _ => {}
            }
        }
        first
    }

    /// The path to use for a new object `name`, if that is through an assign with
    /// several directories: in the first that has the directory the object is to
    /// be in, on an image or the host. `CreateDir`, `MakeLink` and `Open` with
    /// `MODE_READWRITE`, which makes a file too, search that way
    /// (measured on Kickstart 3.1 and 3.2, which go on while the error is 205),
    /// where `MODE_NEWFILE` and `Rename` only use the first. `None` if none has it, or
    /// for any other name.
    pub(crate) fn where_the_parent_is(&self, name: &str) -> Option<String> {
        self.parent_search(name, 0)
    }

    fn parent_search(&self, name: &str, depth: usize) -> Option<String> {
        let (assign, rest) = name.split_once(':')?;
        let (parent, _) = rest.trim_end_matches('/').rsplit_once('/')?;
        let vfs = self.vfs.as_ref()?;
        if depth > MAX_ASSIGNS
            || self.dev_volume_named(assign).is_some()
            || vfs.find_volume(assign).is_some()
        {
            return None;
        }
        let targets = vfs.assign_target_list(assign)?;
        let several = targets.len() > 1;
        targets.iter().find_map(|target| {
            let path = in_directory(target, rest);
            let further = self.parent_search(&path, depth + 1);
            if further.is_some() || !several {
                return further;
            }
            let parent = in_directory(target, parent);
            let there = match self.dev_target(&parent) {
                Some(_) => self.dev_has(&parent),
                None => vfs
                    .resolve(&parent, crate::vfs::ResolveMode::MustExist)
                    .is_ok(),
            };
            there.then_some(path)
        })
    }

    /// Whether there is an object at `path`, which is on a device volume.
    fn dev_has(&self, path: &str) -> bool {
        self.dev_target(path)
            .is_some_and(|target| self.dev_has_target(target))
    }

    /// Whether `name` is there already where a call would make it; `None` if
    /// that is not on a device volume.
    pub(crate) fn dev_has_first(&self, name: &str) -> Option<bool> {
        Some(self.dev_has_target(self.dev_first_target(name)?))
    }

    fn dev_has_target(&self, (vol, base, rest): (usize, u32, String)) -> bool {
        let mut s = Scratch::new(0);
        let Ok(bptr) = s.put_name(&latin1_bytes(&rest)) else {
            return false;
        };
        let args = [base, bptr, SHARED_LOCK as u32, 0, 0, 0, 0];
        let (lock, error) = self.dev_call(vol, action::LOCATE_OBJECT, args, &mut s);
        if error != 0 {
            return error as i32 != crate::dosfile::ERROR_OBJECT_NOT_FOUND;
        }
        self.dev_call(vol, action::FREE_LOCK, [lock, 0, 0, 0, 0, 0, 0], &mut s);
        true
    }

    /// `name` spelled as a path on the device volume it is on (`DH0:sub/x`),
    /// through an assign or relative to the current directory; `None` if it
    /// is not on one.
    pub(crate) fn dev_canonical_name(&self, name: &str) -> Option<String> {
        let (vol, base, rest) = self.dev_target(name)?;
        Some(self.dev_spelled(vol, base, &rest))
    }

    /// [`Self::dev_canonical_name`] of what isn't searched for: with
    /// [`Self::dev_first_target`].
    pub(crate) fn dev_first_name(&self, name: &str) -> Option<String> {
        let (vol, base, rest) = self.dev_first_target(name)?;
        Some(self.dev_spelled(vol, base, &rest))
    }

    /// The path (`DH0:sub/x`) of what [`Self::dev_target`] gives.
    fn dev_spelled(&self, vol: usize, base: u32, rest: &str) -> String {
        let dir = if base == 0 {
            format!("{}:", self.dev.volumes[vol].name)
        } else {
            self.dev_amiga_path(vol, base)
        };
        let sep = if dir.ends_with([':', '/']) || rest.is_empty() {
            ""
        } else {
            "/"
        };
        // The disk's spelling, as `dev_amiga_path` gives for a lock on it.
        format!("{dir}{sep}{}", compose_latin1(rest))
    }

    fn dev_amiga_path(&self, vol: usize, handle: u32) -> String {
        let v = self.dev.volumes[vol].vol.clone();
        let rel = v.borrow_mut().lock_path(handle).unwrap_or_default();
        format!("{}:{}", self.dev.volumes[vol].name, latin1_string(&rel))
    }

    /// Makes the guest `FileLock` for service lock `handle`.
    fn dev_new_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        vol: usize,
        handle: u32,
        access: i32,
    ) -> Result<u32, i32> {
        let path = self.dev_amiga_path(vol, handle);
        match self.new_lock(heap, mem, device_lock_host_path(), path, access) {
            Ok(bptr) => {
                self.dev
                    .locks
                    .insert(addr_from_bptr(bptr), DevLock { vol, handle });
                Ok(bptr)
            }
            Err(code) => {
                let mut s = Scratch::new(0);
                self.dev_call(vol, action::FREE_LOCK, [handle, 0, 0, 0, 0, 0, 0], &mut s);
                Err(code)
            }
        }
    }

    /// `Lock(name)` on a device volume; `None` if `name` is not on one.
    pub(crate) fn dev_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        access: i32,
    ) -> Option<Result<u32, i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) = self.dev_call(
            vol,
            action::LOCATE_OBJECT,
            [base, bptr, access as u32, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        Some(self.dev_new_lock(heap, mem, vol, res1, access))
    }

    /// `UnLock`; whether `addr` was a device lock (and is now freed).
    pub(crate) fn dev_unlock(&mut self, heap: &mut GuestHeap, addr: u32) -> bool {
        let Some(lock) = self.dev.locks.remove(&addr) else {
            return false;
        };
        let mut s = Scratch::new(0);
        self.dev_call(
            lock.vol,
            action::FREE_LOCK,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        self.exnext.remove(&addr);
        if let Some(entry) = self.locks.remove(&addr) {
            let _ = heap.free(addr);
            self.released_lock_paths.insert(addr, entry.amiga_path);
        }
        true
    }

    /// A copy of the service lock `handle` for the runtime itself, which isn't
    /// in the way of the guest's own.
    fn dev_runtime_lock(&self, vol: usize, handle: u32) -> Option<u32> {
        let volume = self.dev.volumes[vol].vol.clone();
        volume.borrow_mut().runtime_lock(handle)
    }

    /// A shared copy of the device lock `addr`, even of an exclusive one;
    /// `None` if it isn't one.
    pub(crate) fn dev_dup_any_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Option<Result<u32, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let volume = self.dev.volumes[lock.vol].vol.clone();
        let copy = volume.borrow_mut().copy_any_lock(lock.handle)?;
        Some(self.dev_new_lock(heap, mem, lock.vol, copy, SHARED_LOCK))
    }

    /// Whether `NameFromLock` can lock its way up from the device lock `addr`.
    pub(crate) fn dev_way_up_is_free(&self, addr: u32) -> Option<bool> {
        let lock = *self.dev.locks.get(&addr)?;
        let volume = self.dev.volumes[lock.vol].vol.clone();
        Some(volume.borrow_mut().way_up_is_free(lock.handle))
    }

    /// `ChangeMode`; `None` if `addr` is no lock or file on a device volume.
    pub(crate) fn dev_change_mode(
        &mut self,
        change_type: i32,
        addr: u32,
        exclusive: bool,
    ) -> Option<Result<(), i32>> {
        let (vol, handle) = match change_type {
            crate::doslock::CHANGE_LOCK => {
                let lock = self.dev.locks.get(&addr)?;
                (lock.vol, lock.handle)
            }
            crate::doslock::CHANGE_FH => self.dev_file(addr)?,
            _ => return None,
        };
        let volume = self.dev.volumes[vol].vol.clone();
        let done = volume.borrow_mut().change_mode(handle, exclusive);
        Some(done.map_err(|code| code as i32))
    }

    /// `OpenFromLock`: the open file made of the device lock `addr`, which is
    /// gone then; `None` if it isn't one.
    pub(crate) fn dev_open_from_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Option<Result<u32, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let fh = match self.alloc_file_handle(heap, mem, false) {
            Ok(fh) => fh,
            Err(code) => return Some(Err(code)),
        };
        let volume = self.dev.volumes[lock.vol].vol.clone();
        let opened = volume.borrow_mut().open_from_lock(lock.handle);
        let handle = match opened {
            Ok(handle) => handle,
            Err(code) => {
                let _ = heap.free(crate::dosfile::file_handle_block(fh));
                return Some(Err(code as i32));
            }
        };
        // The service's lock is gone already.
        self.dev.locks.remove(&addr);
        self.locks.remove(&addr);
        self.exnext.remove(&addr);
        let _ = heap.free(addr);
        self.handles.insert(
            fh,
            HostHandle::Device {
                vol: lock.vol,
                handle,
            },
        );
        Some(Ok(crate::guestmem::bptr_from_addr(fh)))
    }

    /// Whether two device files are open on the same one.
    pub(crate) fn dev_same_file(&self, a: u32, b: u32) -> bool {
        let object = |addr| {
            let (vol, handle) = self.dev_file(addr)?;
            let volume = self.dev.volumes[vol].vol.clone();
            let lba = volume.borrow_mut().object_of(handle)?;
            Some((vol, lba))
        };
        object(a).is_some_and(|a| Some(a) == object(b))
    }

    /// Gives the locks on `vol`, and the `MatchFirst` scans of the directories
    /// they are on, their names again after a `Rename` there.
    fn dev_refresh_names(&mut self, vol: usize) {
        let locks: Vec<(u32, u32)> = self
            .dev
            .locks
            .iter()
            .filter(|(_, lock)| lock.vol == vol)
            .map(|(addr, lock)| (*addr, lock.handle))
            .collect();
        let mut renamed = HashMap::new();
        for (addr, handle) in locks {
            let path = self.dev_amiga_path(vol, handle);
            if let Some(entry) = self.locks.get_mut(&addr)
                && entry.amiga_path != path
            {
                let old = std::mem::replace(&mut entry.amiga_path, path.clone());
                renamed.insert(old, path);
            }
        }
        if !renamed.is_empty() {
            for scan in self.anchor_states.values_mut() {
                scan.rename(&|name| renamed.get(name).cloned(), &|_| None);
            }
        }
    }

    /// Takes in what a command that ran in a runtime of its own renamed on the
    /// volumes it shares with this one.
    pub(crate) fn dev_after_command(&mut self) {
        for vol in 0..self.dev.volumes.len() {
            self.dev_refresh_names(vol);
        }
    }

    /// Frees all locks and files that this runtime has on the volumes, which it
    /// shares with the one that started it: the program has ended.
    pub(crate) fn dev_release_all(&mut self) {
        let files: Vec<u32> = self
            .handles
            .iter()
            .filter(|(_, open)| matches!(open, HostHandle::Device { .. }))
            .map(|(addr, _)| *addr)
            .collect();
        for addr in files {
            self.dev_end(addr);
        }
        let mut locks: Vec<DevLock> = self.dev.locks.drain().map(|(_, lock)| lock).collect();
        let (cwd, progdir) = self.dev_take_process_dirs();
        locks.extend(cwd.into_iter().chain(progdir));
        for process in self.parked_procs.values_mut() {
            locks.extend(process.dev_cwd.take());
            locks.extend(process.dev_progdir.take());
        }
        for lock in locks {
            self.dev_release_lock(lock);
        }
    }

    /// `DupLock`; `None` if `addr` is not a device lock.
    pub(crate) fn dev_dup_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Option<Result<u32, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::COPY_DIR,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        Some(self.dev_new_lock(heap, mem, lock.vol, res1, SHARED_LOCK))
    }

    /// `ParentDir`; `None` if `addr` is not a device lock (`0` is the
    /// current directory, which is one when [`DeviceState::cwd`] is set).
    pub(crate) fn dev_parent_dir(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Option<Result<u32, i32>> {
        let lock = if addr == 0 {
            self.dev.cwd?
        } else {
            *self.dev.locks.get(&addr)?
        };
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::PARENT,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        if res1 == 0 {
            // A volume root has no parent: not an error.
            return Some(Ok(0));
        }
        Some(self.dev_new_lock(heap, mem, lock.vol, res1, SHARED_LOCK))
    }

    /// `Examine` or `ExNext`; `None` if `addr` is not a device lock.
    pub(crate) fn dev_examine(
        &mut self,
        mem: &mut dyn AddressSpace,
        addr: u32,
        fib_addr: u32,
        next: bool,
    ) -> Option<Result<(), i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        // ExNext's place in the directory is fib_DiskKey, which the guest
        // carries between calls; Examine starts it again.
        if next {
            for i in 0..4 {
                s.0[FIB_AT as usize + i] = mem.read_u8(fib_addr.wrapping_add(i as u32));
            }
        }
        let which = if next {
            action::EXAMINE_NEXT
        } else {
            action::EXAMINE_OBJECT
        };
        let (res1, res2) = self.dev_call(
            lock.vol,
            which,
            [lock.handle, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res1 == DOSFALSE {
            return Some(Err(match res2 {
                err::NO_MORE_ENTRIES => ERROR_NO_MORE_ENTRIES,
                other => other as i32,
            }));
        }
        fib_out(mem, fib_addr, &s);
        Some(Ok(()))
    }

    /// `CurrentDir` onto a device lock; `None` if `addr` is not one. Leaving
    /// a device directory for a host one is [`Self::dev_leave_cwd`].
    pub(crate) fn dev_current_dir(&mut self, addr: u32) -> Option<Result<u32, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let Some(copy) = self.dev_runtime_lock(lock.vol, lock.handle) else {
            return Some(Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND));
        };
        self.dev_leave_cwd();
        self.dev_set_cwd(Some(DevLock {
            vol: lock.vol,
            handle: copy,
        }));
        let old = self.current_dir_lock.map(crate::guestmem::bptr_from_addr);
        self.current_dir_lock = Some(addr);
        Some(Ok(old.unwrap_or(0)))
    }

    /// A new service lock on the object the guest lock `addr` is on, for a
    /// process to hold as its own; `None` if `addr` isn't a device lock.
    pub(crate) fn dev_copy_lock_of(&self, addr: u32) -> Option<DevLock> {
        let lock = *self.dev.locks.get(&addr)?;
        self.dev_runtime_lock(lock.vol, lock.handle)
            .map(|handle| DevLock {
                vol: lock.vol,
                handle,
            })
    }

    /// The running process's device current directory and `PROGDIR:`, taken
    /// out of the runtime for [`crate::dosproc`] to park (they belong to one
    /// process, as the host ones do).
    pub(crate) fn dev_take_process_dirs(&mut self) -> (Option<DevLock>, Option<DevLock>) {
        (self.dev.cwd.take(), self.dev.progdir.take())
    }

    /// Makes `cwd` and `progdir` the running process's device directories.
    pub(crate) fn dev_load_process_dirs(&mut self, cwd: Option<DevLock>, progdir: Option<DevLock>) {
        self.dev.cwd = cwd;
        self.dev.progdir = progdir;
    }

    /// Makes the current directory a copy of the device lock `lock_addr`, as
    /// `CurrentDir` does; whether it is one.
    #[cfg(test)]
    pub(crate) fn dev_adopt_cwd_of(&mut self, lock_addr: u32) -> bool {
        let Some(copy) = self.dev_copy_lock_of(lock_addr) else {
            return false;
        };
        self.dev_leave_cwd();
        self.dev.cwd = Some(copy);
        true
    }

    /// `PROGDIR:` no longer on a device volume.
    pub(crate) fn dev_clear_progdir(&mut self) {
        if let Some(old) = self.dev.progdir.take() {
            self.dev_release_lock(old);
        }
    }

    /// Makes `PROGDIR:` a copy of the device lock `lock_addr`; whether it is
    /// one.
    pub(crate) fn dev_set_progdir(&mut self, lock_addr: u32) -> bool {
        let Some(lock) = self.dev.locks.get(&lock_addr).copied() else {
            return false;
        };
        let Some(copy) = self.dev_runtime_lock(lock.vol, lock.handle) else {
            return false;
        };
        if let Some(old) = self.dev.progdir.replace(DevLock {
            vol: lock.vol,
            handle: copy,
        }) {
            self.dev_release_lock(old);
        }
        true
    }

    /// Drops the device current directory, if there is one.
    pub(crate) fn dev_leave_cwd(&mut self) {
        if let Some(cwd) = self.dev_set_cwd(None) {
            self.dev_release_lock(cwd);
        }
    }

    /// Frees a lock the runtime itself holds on the filesystem service.
    pub(crate) fn dev_release_lock(&self, lock: DevLock) {
        let mut s = Scratch::new(0);
        self.dev_call(
            lock.vol,
            action::FREE_LOCK,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
    }

    /// The device current directory as a volume index and service lock, for
    /// a child runtime to be given a copy of ([`Self::dev_adopt_cwd`]).
    pub(crate) fn dev_cwd(&self) -> Option<(usize, u32)> {
        self.dev.cwd.map(|c| (c.vol, c.handle))
    }

    /// Makes the current directory a copy of the parent runtime's lock, which
    /// a `System()`/`Execute()` child inherits as it would on an Amiga.
    pub(crate) fn dev_adopt_cwd(&mut self, vol: usize, handle: u32) {
        if let Some(copy) = self.dev_runtime_lock(vol, handle) {
            self.dev_set_cwd(Some(DevLock { vol, handle: copy }));
        }
    }

    /// `SameLock`; `None` unless at least one is a device lock.
    pub(crate) fn dev_same_lock(&self, a: u32, b: u32) -> Option<i32> {
        let (la, lb) = (
            self.dev.locks.get(&a).copied(),
            self.dev.locks.get(&b).copied(),
        );
        if la.is_none() && lb.is_none() {
            return None;
        }
        let (Some(la), Some(lb)) = (la, lb) else {
            return Some(crate::doslock::LOCK_DIFFERENT);
        };
        if la.vol != lb.vol {
            return Some(crate::doslock::LOCK_DIFFERENT);
        }
        let mut s = Scratch::new(0);
        let (same, _) = self.dev_call(
            la.vol,
            action::SAME_LOCK,
            [la.handle, lb.handle, 0, 0, 0, 0, 0],
            &mut s,
        );
        Some(if same == DOSTRUE {
            crate::doslock::LOCK_SAME
        } else {
            crate::doslock::LOCK_SAME_VOLUME
        })
    }

    /// `Open(name, mode)` on a device volume; `None` if `name` is not on one.
    pub(crate) fn dev_open(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        access_mode: i32,
    ) -> Option<Result<u32, i32>> {
        let opened = match self.dev_open_file(name, access_mode)? {
            Ok(opened) => opened,
            Err(code) => return Some(Err(code)),
        };
        let addr = match self.alloc_file_handle(heap, mem, false) {
            Ok(a) => a,
            Err(code) => {
                if let HostHandle::Device { vol, handle } = opened {
                    let mut s = Scratch::new(0);
                    self.dev_call(vol, action::END, [handle, 0, 0, 0, 0, 0, 0], &mut s);
                }
                return Some(Err(code));
            }
        };
        self.handles.insert(addr, opened);
        Some(Ok(crate::guestmem::bptr_from_addr(addr)))
    }

    /// Opens `name` on the filesystem service, without a guest `FileHandle`:
    /// [`Self::dev_open`] makes one, and the packet-level open is given the
    /// caller's. `None` if `name` is not on a device volume.
    pub(crate) fn dev_open_file(
        &self,
        name: &str,
        access_mode: i32,
    ) -> Option<Result<HostHandle, i32>> {
        let (vol, base, rest) = if access_mode == MODE_OLDFILE {
            self.dev_target(name)?
        } else {
            self.dev_first_target(name)?
        };
        let which = match access_mode {
            MODE_OLDFILE => action::FINDINPUT,
            MODE_NEWFILE => action::FINDOUTPUT,
            MODE_READWRITE => action::FINDUPDATE,
            _ => return Some(Err(crate::dosfile::ERROR_ACTION_NOT_KNOWN)),
        };
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) = self.dev_call(vol, which, [0, base, bptr, 0, 0, 0, 0], &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        Some(Ok(HostHandle::Device { vol, handle: res2 }))
    }

    /// Closes the device file open under `addr`, if there is one, leaving the
    /// guest's `FileHandle` alone; whether there was. A host file closes when
    /// its entry in `handles` goes, but the filesystem service has to be
    /// told, or the file stays in use for the rest of the run.
    pub(crate) fn dev_end(&mut self, addr: u32) -> bool {
        let Some((vol, handle)) = self.dev_file(addr) else {
            return false;
        };
        self.handles.remove(&addr);
        self.forget_records(addr);
        let mut s = Scratch::new(0);
        self.dev_call(vol, action::END, [handle, 0, 0, 0, 0, 0, 0], &mut s);
        true
    }

    /// `Close` of a device file; whether `addr` was one.
    pub(crate) fn dev_close(&mut self, heap: &mut GuestHeap, addr: u32) -> bool {
        if !self.dev_end(addr) {
            return false;
        }
        // A handle the guest got from AllocDosObject(DOS_FILEHANDLE) is freed
        // by its own FreeDosObject, not by the ACTION_END that closes it.
        if !self.dos_object_filehandles.contains(&addr) {
            let _ = heap.free(crate::dosfile::file_handle_block(addr));
        }
        true
    }

    fn dev_file(&self, addr: u32) -> Option<(usize, u32)> {
        match self.handles.get(&addr) {
            Some(HostHandle::Device { vol, handle }) => Some((*vol, *handle)),
            _ => None,
        }
    }

    /// `Read` of a device file; `None` if `addr` is not one.
    pub(crate) fn dev_read(&mut self, addr: u32, len: usize) -> Option<Result<Vec<u8>, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        Some(self.dev_read_handle(vol, handle, len))
    }

    /// Reads up to `len` bytes of the service's file `handle`. A filesystem
    /// returns fewer than it was asked for only at the end of the file, and
    /// programs that read a whole file in one `Read` rely on that, so a
    /// request larger than one packet moves is as many packets as it takes.
    fn dev_read_handle(&self, vol: usize, handle: u32, len: usize) -> Result<Vec<u8>, i32> {
        let mut out = Vec::new();
        while out.len() < len {
            let want = (len - out.len()).min(MAX_TRANSFER);
            let mut s = Scratch::new(want);
            let (n, res2) = self.dev_call(
                vol,
                action::READ,
                [handle, DATA_AT, want as u32, 0, 0, 0, 0],
                &mut s,
            );
            if n == crate::ffsvol::READ_WRITE_ERROR {
                return Err(res2 as i32);
            }
            let n = (n as usize).min(want);
            out.extend_from_slice(&s.0[DATA_AT as usize..DATA_AT as usize + n]);
            if n < want {
                break;
            }
        }
        Ok(out)
    }

    /// `Write` to a device file; `None` if `addr` is not one.
    pub(crate) fn dev_write(&mut self, addr: u32, data: &[u8]) -> Option<Result<usize, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        let (done, error) = self.dev_write_handle(vol, handle, data);
        // Whatever became of the rest.
        if done != 0 {
            self.changed_files.insert(addr);
        }
        Some(error.map_or(Ok(done), Err))
    }

    /// Writes to the service's file `handle`: how many bytes went in, and the error
    /// that ended it.
    fn dev_write_handle(&self, vol: usize, handle: u32, data: &[u8]) -> (usize, Option<i32>) {
        let mut done = 0;
        for chunk in data.chunks(MAX_TRANSFER) {
            let mut s = Scratch::new(chunk.len());
            s.0[DATA_AT as usize..].copy_from_slice(chunk);
            let (n, res2) = self.dev_call(
                vol,
                action::WRITE,
                [handle, DATA_AT, chunk.len() as u32, 0, 0, 0, 0],
                &mut s,
            );
            if n == crate::ffsvol::READ_WRITE_ERROR {
                return (done, Some(res2 as i32));
            }
            done += n as usize;
            if (n as usize) < chunk.len() {
                break;
            }
        }
        (done, None)
    }

    /// `SetFileSize` of a device file; `None` if `addr` is not one.
    pub(crate) fn dev_set_file_size(
        &mut self,
        addr: u32,
        offset: i32,
        offset_mode: i32,
    ) -> Option<Result<i32, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        let mut s = Scratch::new(0);
        let (size, res2) = self.dev_call(
            vol,
            action::SET_FILE_SIZE,
            [handle, offset as u32, offset_mode as u32, 0, 0, 0, 0],
            &mut s,
        );
        if size == crate::ffsvol::READ_WRITE_ERROR {
            return Some(Err(res2 as i32));
        }
        Some(Ok(size as i32))
    }

    /// `Seek` of a device file; `None` if `addr` is not one. Returns the old
    /// position.
    pub(crate) fn dev_seek(
        &mut self,
        addr: u32,
        position: i32,
        offset_mode: i32,
    ) -> Option<Result<i32, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        let mut s = Scratch::new(0);
        let (old, res2) = self.dev_call(
            vol,
            action::SEEK,
            [handle, position as u32, offset_mode as u32, 0, 0, 0, 0],
            &mut s,
        );
        if old == crate::ffsvol::READ_WRITE_ERROR {
            return Some(Err(res2 as i32));
        }
        Some(Ok(old as i32))
    }

    /// `CreateDir(name)`; `None` if `name` is not on a device volume. Locks
    /// the new directory exclusively.
    pub(crate) fn dev_create_dir(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
    ) -> Option<Result<u32, i32>> {
        let (vol, base, rest) = self.dev_first_target(name)?;
        let place = self.dev_place(vol, base, &rest, false);
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) =
            self.dev_call(vol, action::CREATE_DIR, [base, bptr, 0, 0, 0, 0, 0], &mut s);
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        self.changed(&place, Links::Ignored);
        Some(self.dev_new_lock(heap, mem, vol, res1, crate::doslock::EXCLUSIVE_LOCK))
    }

    /// `DeleteFile(name)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_delete(&self, name: &str) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let place = self.dev_place(vol, base, &rest, false);
        let mut s = Scratch::new(0);
        Some(
            s.put_name(&latin1_bytes(&rest))
                .and_then(|bptr| {
                    done(self.dev_call(
                        vol,
                        action::DELETE_OBJECT,
                        [base, bptr, 0, 0, 0, 0, 0],
                        &mut s,
                    ))
                })
                .inspect(|()| self.changed(&place, Links::Ignored)),
        )
    }

    /// Whether `name` begins with one that no volume or assign has.
    pub(crate) fn on_no_volume(&self, name: &str) -> bool {
        self.dev_first_target(name).is_none()
            && self.vfs.as_ref().is_some_and(|vfs| {
                matches!(
                    vfs.resolve(name, crate::vfs::ResolveMode::ParentMustExist),
                    Err(crate::vfs::VfsError::UnknownVolume { .. })
                )
            })
    }

    /// `Rename(old, new)`; `None` if neither name is on a device volume. A
    /// rename from one volume to another is `ERROR_RENAME_ACROSS_DEVICES`.
    pub(crate) fn dev_rename(&mut self, old: &str, new: &str) -> Option<Result<(), i32>> {
        use crate::dosfile::ERROR_RENAME_ACROSS_DEVICES;
        let (vol, base, rest, base2, rest2) =
            match (self.dev_first_target(old), self.dev_first_target(new)) {
                (None, None) => return None,
                (Some((vol, base, rest)), Some((vol2, base2, rest2))) if vol == vol2 => {
                    (vol, base, rest, base2, rest2)
                }
                // One is on no volume at all.
                _ if [old, new].iter().any(|name| self.on_no_volume(name)) => {
                    return Some(Err(crate::dosfile::ERROR_DEVICE_NOT_MOUNTED));
                }
                // Two device volumes, or one end on one and the other not.
                _ => return Some(Err(ERROR_RENAME_ACROSS_DEVICES)),
            };
        let places = (
            self.dev_place(vol, base, &rest, false),
            self.dev_place(vol, base2, &rest2, false),
        );
        let mut s = Scratch::new(0);
        let names = s
            .put_name(&latin1_bytes(&rest))
            .and_then(|a| Ok((a, s.put_name2(&latin1_bytes(&rest2))?)));
        let renamed = names.and_then(|(from_name, to_name)| {
            done(self.dev_call(
                vol,
                action::RENAME_OBJECT,
                [base, from_name, base2, to_name, 0, 0, 0],
                &mut s,
            ))
        });
        if renamed.is_ok() {
            self.dev_refresh_names(vol);
            self.changed(&places.0, Links::Ignored);
            self.changed(&places.1, Links::Told);
        }
        Some(renamed)
    }

    /// `MakeLink(name, lock, FALSE)`: a hard link to the object `dest` locks.
    /// `None` if neither is on a device volume. Both have to be on the one
    /// volume, since a link is a pointer into it; a lock on another volume,
    /// or on the host, is a wrong-type object.
    pub(crate) fn dev_make_link_hard(
        &self,
        name: &str,
        dest_lock_addr: u32,
    ) -> Option<Result<(), i32>> {
        const ERROR_OBJECT_WRONG_TYPE: i32 = 212;
        let dest = self.dev.locks.get(&dest_lock_addr).copied();
        let (vol, base, rest) = match (self.dev_first_target(name), dest) {
            (None, None) => return None,
            (Some((vol, base, rest)), Some(d)) if d.vol == vol => (vol, base, rest),
            _ => return Some(Err(ERROR_OBJECT_WRONG_TYPE)),
        };
        let dest = dest.expect("matched above");
        let place = self.dev_place(vol, base, &rest, false);
        let mut s = Scratch::new(0);
        Some(
            s.put_name(&latin1_bytes(&rest))
                .and_then(|bptr| {
                    done(self.dev_call(
                        vol,
                        action::MAKE_LINK,
                        [base, bptr, dest.handle, 0, 0, 0, 0],
                        &mut s,
                    ))
                })
                .inspect(|()| self.changed(&place, Links::Ignored)),
        )
    }

    /// `MakeLink(name, path, TRUE)`: a soft link holding `target` as it is
    /// written; `None` if `name` is not on a device volume.
    pub(crate) fn dev_make_link_soft(&self, name: &str, target: &str) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_first_target(name)?;
        let place = self.dev_place(vol, base, &rest, false);
        let target = latin1_bytes(target);
        let mut s = Scratch::new(target.len() + 1);
        s.0[DATA_AT as usize..DATA_AT as usize + target.len()].copy_from_slice(&target);
        Some(
            s.put_name(&latin1_bytes(&rest))
                .and_then(|bptr| {
                    done(self.dev_call(
                        vol,
                        action::MAKE_LINK,
                        [base, bptr, DATA_AT, 1, 0, 0, 0],
                        &mut s,
                    ))
                })
                .inspect(|()| self.changed(&place, Links::Ignored)),
        )
    }

    /// `ReadLink`: the path the soft link `path` (from the directory
    /// `lock_addr`) holds; `None` if `lock_addr` is not a device lock.
    pub(crate) fn dev_read_link(&self, lock_addr: u32, path: &str) -> Option<Result<Vec<u8>, i32>> {
        const BUFFER: usize = 8192;
        let lock = *self.dev.locks.get(&lock_addr)?;
        let path = latin1_bytes(path);
        if path.len() > NAME_MAX {
            return Some(Err(ERROR_LINE_TOO_LONG));
        }
        let mut s = Scratch::new(BUFFER);
        s.0[NAME_AT as usize..NAME_AT as usize + path.len()].copy_from_slice(&path);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::READ_LINK,
            [lock.handle, NAME_AT, DATA_AT, BUFFER as u32, 0, 0, 0],
            &mut s,
        );
        Some(match res1 {
            0xFFFF_FFFF => Err(res2 as i32),
            0xFFFF_FFFE => Err(ERROR_LINE_TOO_LONG),
            len => Ok(s.0[DATA_AT as usize..DATA_AT as usize + len as usize].to_vec()),
        })
    }

    /// `SetProtection(name, mask)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_protection(&self, name: &str, mask: u32) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let place = self.dev_place(vol, base, &rest, true);
        let mut s = Scratch::new(0);
        Some(
            s.put_name(&latin1_bytes(&rest))
                .and_then(|bptr| {
                    done(self.dev_call(
                        vol,
                        action::SET_PROTECT,
                        [0, base, bptr, mask, 0, 0, 0],
                        &mut s,
                    ))
                })
                .inspect(|()| self.changed(&place, Links::Told)),
        )
    }

    /// `SetOwner(name, owner)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_owner(&self, name: &str, owner: u32) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let place = self.dev_place(vol, base, &rest, true);
        let mut s = Scratch::new(0);
        Some(
            s.put_name(&latin1_bytes(&rest))
                .and_then(|bptr| {
                    done(self.dev_call(
                        vol,
                        action::SET_OWNER,
                        [0, base, bptr, owner, 0, 0, 0],
                        &mut s,
                    ))
                })
                .inspect(|()| self.changed(&place, Links::Told)),
        )
    }

    /// `SetComment(name, comment)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_comment(&self, name: &str, comment: &[u8]) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let place = self.dev_place(vol, base, &rest, true);
        let mut s = Scratch::new(0);
        let names = s
            .put_name(&latin1_bytes(&rest))
            .and_then(|a| Ok((a, s.put_name2(comment)?)));
        Some(
            names
                .and_then(|(name_bptr, comment_bptr)| {
                    done(self.dev_call(
                        vol,
                        action::SET_COMMENT,
                        [0, base, name_bptr, comment_bptr, 0, 0, 0],
                        &mut s,
                    ))
                })
                .inspect(|()| self.changed(&place, Links::Told)),
        )
    }

    /// `SetFileDate(name, date)`, with the `struct DateStamp` at `date_ptr`;
    /// `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_date(
        &self,
        mem: &dyn AddressSpace,
        name: &str,
        date_ptr: u32,
    ) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let place = self.dev_place(vol, base, &rest, true);
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        for i in 0..12 {
            s.0[DATE_AT as usize + i as usize] = mem.read_u8(date_ptr.wrapping_add(i));
        }
        Some(
            done(self.dev_call(
                vol,
                action::SET_DATE,
                [0, base, bptr, DATE_AT, 0, 0, 0],
                &mut s,
            ))
            .inspect(|()| self.changed(&place, Links::Told)),
        )
    }

    /// The place of what a call is about to change, as [`Self::dev_target`] or
    /// [`Self::dev_first_target`] gives it, for [`Self::changed`]. With `follow`
    /// the call goes through a soft link.
    fn dev_place(&self, vol: usize, base: u32, rest: &str, follow: bool) -> Option<Place> {
        if !self.notify.any() {
            return None;
        }
        Some(self.dev_real_place(&self.dev_spelled(vol, base, rest), follow))
    }

    /// The place of `path` (`DH0:dir/file`), without the soft links in it: in
    /// its directories, and with `follow` the object too.
    pub(crate) fn dev_real_place(&self, path: &str, follow: bool) -> Place {
        let Some((volume, rest)) = path.split_once(':') else {
            return Place::on_image(path);
        };
        let Some(vol) = self.dev_volume_named(volume) else {
            return Place::on_image(path);
        };
        let service = self.dev.volumes[vol].vol.clone();
        let real = service
            .borrow_mut()
            .without_links(&latin1_bytes(rest), follow);
        Place::on_image(&format!("{volume}:{}", latin1_string(&real)))
    }

    /// The header block of the object that `path` (`DH0:dir/file`) names, and
    /// its volume, for telling hard links to one object. `None` for a soft link.
    pub(crate) fn dev_object_at(&self, path: &str) -> Option<(usize, u64)> {
        let (volume, rest) = path.split_once(':')?;
        let vol = self.dev_volume_named(volume)?;
        let volume = self.dev.volumes[vol].vol.clone();
        let object = volume.borrow_mut().object_named(&latin1_bytes(rest))?;
        Some((vol, object))
    }

    /// Whether `name` is on a volume held in a disk image: names one, or has
    /// no volume part while the current directory is on one.
    pub(crate) fn names_device_volume(&self, name: &str) -> bool {
        self.dev_target(name).is_some()
    }

    /// The index of the device volume `name` (`DH0:`) names, for the calls
    /// that act on a whole volume. Anything after the colon is ignored: they
    /// act on the device a path is on, as a handler found by `DeviceProc`
    /// does. A name with no colon names no device here.
    fn dev_volume_index(&self, name: &str) -> Option<usize> {
        let (volume, _) = name.split_once(':')?;
        self.dev_volume_named(volume)
    }

    /// A whole-volume packet action: `Ok(())` or the `IoErr()` code.
    fn dev_volume_action(
        &self,
        vol: usize,
        action: u32,
        args: [u32; 7],
        s: &mut Scratch,
    ) -> Result<(), i32> {
        let (res1, res2) = self.dev_call(vol, action, args, s);
        if res1 == DOSTRUE {
            Ok(())
        } else {
            Err(res2 as i32)
        }
    }

    /// `Inhibit(name, on)`; `None` if `name` isn't a device volume's
    /// (`DH0:`). While inhibited the volume answers every call but another
    /// `Inhibit`, `Format` and `Info` with `ERROR_NOT_A_DOS_DISK`.
    pub(crate) fn dev_inhibit(&self, name: &str, on: bool) -> Option<Result<(), i32>> {
        let vol = self.dev_volume_index(name)?;
        let mut s = Scratch::new(0);
        Some(self.dev_volume_action(
            vol,
            action::INHIBIT,
            [u32::from(on), 0, 0, 0, 0, 0, 0],
            &mut s,
        ))
    }

    /// `ACTION_FLUSH`: writes every disk image through to the host's disk. The
    /// volumes share one handler port, so the packet names none of them: every
    /// one is tried, and the error is that of the first that failed.
    pub(crate) fn dev_flush(&self) -> Result<(), i32> {
        let mut result = Ok(());
        for vol in 0..self.dev.volumes.len() {
            let done = self.dev_volume_action(vol, action::FLUSH, [0; 7], &mut Scratch::new(0));
            // An inhibited volume refuses; inhibiting it flushed it.
            if done != Err(crate::ffsvol::err::NOT_A_DOS_DISK as i32) {
                result = result.and(done);
            }
        }
        result
    }

    /// `Format(name, label, dostype)`: an empty filesystem of `dostype`
    /// with the volume name `label`; `None` if `name` isn't a device
    /// volume's. The volume has to be inhibited, as the autodoc says.
    pub(crate) fn dev_format(
        &self,
        name: &str,
        label: &str,
        dostype: u32,
    ) -> Option<Result<(), i32>> {
        let vol = self.dev_volume_index(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(label)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        Some(self.dev_volume_action(vol, action::FORMAT, [bptr, dostype, 0, 0, 0, 0, 0], &mut s))
    }

    /// `Relabel(name, new)`: the volume's name; `None` if `name` isn't a
    /// device volume's.
    pub(crate) fn dev_relabel(&self, name: &str, new: &str) -> Option<Result<(), i32>> {
        let vol = self.dev_volume_index(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(new)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        Some(self.dev_volume_action(vol, action::RENAME_DISK, [bptr, 0, 0, 0, 0, 0, 0], &mut s))
    }

    /// Whether `addr` is a lock on a device volume.
    pub(crate) fn is_device_lock(&self, addr: u32) -> bool {
        self.dev.locks.contains_key(&addr)
    }

    /// The Amiga path of an open device file, as it is now: it, or a directory
    /// above it, may have been renamed since, by another runtime that shares the
    /// volume too. `None` if `fh_addr` is not one.
    pub(crate) fn dev_fh_path(&self, fh_addr: u32) -> Option<String> {
        let (vol, handle) = self.dev_file(fh_addr)?;
        Some(self.dev_amiga_path(vol, handle))
    }

    /// `DupLockFromFH`; `None` if `fh_addr` is not a device file. `0` on
    /// failure, as the call answers.
    pub(crate) fn dev_dup_lock_from_fh(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
    ) -> Option<u32> {
        let path = self.dev_fh_path(fh_addr)?;
        let lock = self.dev_lock(heap, mem, &path, SHARED_LOCK)?;
        Some(lock.unwrap_or_else(|code| {
            self.set_io_err(code);
            0
        }))
    }

    /// `ParentOfFH`; `None` if `fh_addr` is not a device file. `0` for a
    /// file with no parent to name, or on failure.
    pub(crate) fn dev_parent_of_fh(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
    ) -> Option<u32> {
        let path = self.dev_fh_path(fh_addr)?;
        let Some((vol, rest)) = path.split_once(':') else {
            return Some(0);
        };
        let mut parts: Vec<&str> = rest.split('/').filter(|c| !c.is_empty()).collect();
        if parts.pop().is_none() {
            return Some(0);
        }
        let parent = format!("{vol}:{}", parts.join("/"));
        Some(
            self.dev_lock(heap, mem, &parent, SHARED_LOCK)
                .and_then(Result::ok)
                .unwrap_or(0),
        )
    }

    /// `ExamineFH`; `None` if `fh_addr` is not a device file. Works on a file
    /// that is open exclusively, by this handle.
    pub(crate) fn dev_examine_fh(
        &self,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
        fib_addr: u32,
    ) -> Option<Result<(), i32>> {
        let (vol, handle) = self.dev_file(fh_addr)?;
        let Some(lock) = self.dev_runtime_lock(vol, handle) else {
            return Some(Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND));
        };
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            vol,
            action::EXAMINE_OBJECT,
            [lock, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        self.dev_call(vol, action::FREE_LOCK, [lock, 0, 0, 0, 0, 0, 0], &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        fib_out(mem, fib_addr, &s);
        Some(Ok(()))
    }

    /// Whether the device lock `addr` is a directory; `None` if it is not a
    /// device lock.
    pub(crate) fn dev_lock_is_dir(&self, addr: u32) -> Option<Result<bool, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::EXAMINE_OBJECT,
            [lock.handle, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        Some(if res1 == DOSTRUE {
            Ok(fib_entry_type(&s) > 0)
        } else {
            Err(res2 as i32)
        })
    }

    /// The entries of the directory the device lock `addr` is, in the order
    /// the directory holds them; `None` if `addr` is not a device lock.
    pub(crate) fn dev_list_dir(&self, addr: u32) -> Option<Result<Vec<DevEntry>, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let args = [lock.handle, FIB_AT / 4, 0, 0, 0, 0, 0];
        let (res1, res2) = self.dev_call(lock.vol, action::EXAMINE_OBJECT, args, &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        if fib_entry_type(&s) <= 0 {
            return Some(Err(crate::dosfile::ERROR_OBJECT_WRONG_TYPE));
        }
        let mut out = Vec::new();
        loop {
            // A directory this large, or one whose hash chain loops, is a
            // damaged disk: fail rather than grow without end.
            if out.len() >= MAX_DIR_ENTRIES {
                return Some(Err(crate::dosfile::ERROR_NO_FREE_STORE));
            }
            // fib_DiskKey, which the service wrote, is where it resumes.
            let (res1, res2) = self.dev_call(lock.vol, action::EXAMINE_NEXT, args, &mut s);
            if res1 != DOSTRUE {
                return Some(if res2 == err::NO_MORE_ENTRIES {
                    Ok(out)
                } else {
                    Err(res2 as i32)
                });
            }
            out.push(dev_entry_of(&s));
        }
    }

    /// Fills the `FileInfoBlock` at `fib_addr` for the entry `entry` of the
    /// directory the device lock `dir_addr` is, or for the lock's own object
    /// when `entry` is `None`, and sets `fib_FileName` to `display_name` (an
    /// `AnchorPath` reports a volume root's name as blank, as a lock
    /// reports it as the volume's). `None` if `dir_addr` is not a device lock.
    pub(crate) fn dev_anchor_fib(
        &self,
        mem: &mut dyn AddressSpace,
        dir_addr: u32,
        entry: Option<&str>,
        fib_addr: u32,
        display_name: &str,
    ) -> Option<Result<(), i32>> {
        let lock = *self.dev.locks.get(&dir_addr)?;
        let mut s = Scratch::new(0);
        let mut target = lock.handle;
        let mut found = None;
        if let Some(entry) = entry {
            // An entry that is locked exclusively is listed all the same.
            let volume = self.dev.volumes[lock.vol].vol.clone();
            let located = volume
                .borrow_mut()
                .runtime_locate(lock.handle, &latin1_bytes(entry));
            match located {
                Ok(handle) => {
                    target = handle;
                    found = Some(handle);
                }
                Err(code) => return Some(Err(code as i32)),
            }
        }
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::EXAMINE_OBJECT,
            [target, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        if let Some(handle) = found {
            self.dev_call(
                lock.vol,
                action::FREE_LOCK,
                [handle, 0, 0, 0, 0, 0, 0],
                &mut s,
            );
        }
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        fib_out(mem, fib_addr, &s);
        let name = latin1_bytes(display_name);
        let n = name.len().min(107);
        for (i, b) in name[..n].iter().enumerate() {
            mem.write_u8(fib_addr.wrapping_add(8 + i as u32), *b);
        }
        mem.write_u8(fib_addr.wrapping_add(8 + n as u32), 0);
        Some(Ok(()))
    }

    /// The whole of the file `name` names, for `LoadSeg`; `None` if `name` is
    /// not on a device volume.
    pub(crate) fn dev_read_file(&mut self, name: &str) -> Option<Result<Vec<u8>, i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) =
            self.dev_call(vol, action::FINDINPUT, [0, base, bptr, 0, 0, 0, 0], &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        let handle = res2;
        // As much as there is: the read stops at the end of the file.
        let result = self.dev_read_handle(vol, handle, usize::MAX);
        self.dev_call(vol, action::END, [handle, 0, 0, 0, 0, 0, 0], &mut s);
        Some(result)
    }

    /// Makes the file `name` with `data` in it, or replaces it; `None` if `name`
    /// is not on a device volume.
    pub(crate) fn dev_write_file(&mut self, name: &str, data: &[u8]) -> Option<Result<(), i32>> {
        let (vol, handle) = match self.dev_open_file(name, MODE_NEWFILE)? {
            Ok(HostHandle::Device { vol, handle }) => (vol, handle),
            Ok(_) => unreachable!("it opens files of device volumes"),
            Err(code) => return Some(Err(code)),
        };
        let (written, error) = self.dev_write_handle(vol, handle, data);
        let mut s = Scratch::new(0);
        let ended = self.dev_call(vol, action::END, [handle, 0, 0, 0, 0, 0, 0], &mut s);
        // Whatever became of it: the old one is gone.
        self.changed_name(name);
        Some(match error {
            Some(code) => Err(code),
            None if written < data.len() => Err(crate::dosfile::ERROR_DISK_FULL),
            None => done(ended),
        })
    }

    /// `Info` for the device volume `lock_addr` is on; `None` if it is not
    /// on one. Fills the guest's 36-byte `InfoData` at `info`, and points
    /// `id_VolumeNode` at the volume's `DosList` node, which real `C:Info`
    /// reads the name through.
    pub(crate) fn dev_info(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        lock_addr: u32,
        info: u32,
    ) -> Option<Result<(), i32>> {
        let vol = match self.dev.locks.get(&lock_addr) {
            Some(lock) => lock.vol,
            // No lock means the current directory's volume.
            None if lock_addr == 0 => self.dev.cwd?.vol,
            None => return None,
        };
        Some(self.dev_info_of(heap, mem, vol, info))
    }

    /// `ACTION_DISK_INFO` for the device volume called `name` (any case), as
    /// `DoPkt` to that volume's `dol_Task` asks for it; `None` if there is
    /// no such volume.
    pub(crate) fn dev_info_named(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        info: u32,
    ) -> Option<Result<(), i32>> {
        let vol = self
            .dev
            .volumes
            .iter()
            .position(|v| v.name.eq_ignore_ascii_case(name))?;
        Some(self.dev_info_of(heap, mem, vol, info))
    }

    /// The names of the volumes mounted from disk images, for the `DosList`.
    pub(crate) fn device_volume_names(&self) -> Vec<String> {
        self.dev.volumes.iter().map(|v| v.name.clone()).collect()
    }

    fn dev_info_of(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        vol: usize,
        info: u32,
    ) -> Result<(), i32> {
        const ID_VOLUMENODE_OFFSET: u32 = 28;
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            vol,
            action::DISK_INFO,
            [INFO_AT / 4, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res1 != DOSTRUE {
            return Err(res2 as i32);
        }
        for i in 0..INFO_LEN {
            mem.write_u8(info.wrapping_add(i), s.0[(INFO_AT + i) as usize]);
        }
        let name = self.dev.volumes[vol].name.clone();
        let node = crate::dosdevlist::volume_node(heap, mem, self, &name);
        mem.write_u32(
            info.wrapping_add(ID_VOLUMENODE_OFFSET),
            crate::guestmem::bptr_from_addr(node),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diskimage::MemBlockDevice;
    use crate::ffsvol::tests::build_test_volume;
    use crate::guestmem::GuestHeap;
    use crate::memory::FlatMemory;

    fn mounted(writable: bool) -> (DosState, GuestHeap, FlatMemory, SharedVolume) {
        let disk = MemBlockDevice::from_bytes(build_test_volume(), false);
        let vol = FfsVolume::open(Rc::new(RefCell::new(disk)), writable, None).unwrap();
        let vol = Rc::new(RefCell::new(vol));
        let vfs = crate::vfs::Vfs::new(crate::vfs::VfsConfig {
            volumes: vec![("SYS".to_string(), std::env::temp_dir())],
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        let mut dos = DosState::new(Some(vfs));
        dos.mount_device_volume("DH0", vol.clone()).unwrap();
        (
            dos,
            GuestHeap::new(0x1000, 0x1_0000),
            FlatMemory::new(0x2_0000),
            vol,
        )
    }

    fn cstr(mem: &FlatMemory, addr: u32) -> String {
        let mut out = Vec::new();
        let mut a = addr;
        while mem.read_u8(a) != 0 {
            out.push(mem.read_u8(a));
            a += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    const FIB: u32 = 0x1_8000;

    #[test]
    fn a_file_that_did_not_fit_has_changed_all_the_same() {
        let (mut dos, ..) = mounted(true);
        dos.notify.start(8, Place::on_image("DH0:big"), false);
        let data = vec![0; 4 << 20];
        let written = dos.dev_write_file("DH0:big", &data);
        assert_eq!(written, Some(Err(crate::dosfile::ERROR_DISK_FULL)));
        assert_eq!(dos.notify.take_pending(), [8]);
    }

    #[test]
    fn a_flush_syncs_every_mounted_disk() {
        /// Counts the syncs, and fails them from the second on.
        struct Counted(MemBlockDevice, Rc<std::cell::Cell<u32>>);
        impl crate::diskimage::BlockDevice for Counted {
            fn total_blocks(&self) -> u64 {
                self.0.total_blocks()
            }
            fn read_only(&self) -> bool {
                self.0.read_only()
            }
            fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> std::io::Result<()> {
                self.0.read_blocks(lba, buf)
            }
            fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> std::io::Result<()> {
                self.0.write_blocks(lba, buf)
            }
            fn sync(&mut self) -> std::io::Result<()> {
                self.1.set(self.1.get() + 1);
                match self.1.get() {
                    1 => Ok(()),
                    _ => Err(std::io::Error::other("no")),
                }
            }
        }
        let mut dos = DosState::new(None);
        let mut syncs = Vec::new();
        for name in ["DH0", "DH1"] {
            let count = Rc::new(std::cell::Cell::new(0));
            let disk = MemBlockDevice::from_bytes(build_test_volume(), false);
            let disk = Rc::new(RefCell::new(Counted(disk, count.clone())));
            let vol = FfsVolume::open(disk, true, None).unwrap();
            dos.mount_device_volume(name, Rc::new(RefCell::new(vol)))
                .unwrap();
            count.set(0);
            syncs.push(count);
        }
        assert_eq!(dos.dev_flush(), Ok(()));
        assert_eq!((syncs[0].get(), syncs[1].get()), (1, 1));
        syncs[1].set(0);
        assert!(dos.dev_flush().is_err(), "the first disk failed");
        assert_eq!((syncs[0].get(), syncs[1].get()), (2, 1));
    }

    #[test]
    fn a_device_volume_is_locked_examined_and_listed_by_name() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let root = dos
            .lock(&mut heap, &mut mem, "dh0:", SHARED_LOCK)
            .expect("the volume root locks, whatever the case of its name");
        let addr = addr_from_bptr(root);
        dos.examine(&mut mem, addr, FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "TestVol", "fib_FileName is a C string");
        let mut names = Vec::new();
        while dos.ex_next(&mut mem, addr, FIB).is_ok() {
            names.push(cstr(&mem, FIB + 8));
        }
        names.sort();
        assert!(names.contains(&"readme.txt".to_string()), "{names:?}");
        assert!(names.contains(&"sub".to_string()), "{names:?}");
        assert_eq!(
            dos.ex_next(&mut mem, addr, FIB),
            Err(ERROR_NO_MORE_ENTRIES),
            "the directory is exhausted"
        );
        dos.unlock(&mut heap, addr);
        assert!(dos.dev.locks.is_empty() && dos.locks.is_empty());
    }

    #[test]
    fn a_missing_object_fails_with_object_not_found() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert_eq!(
            dos.lock(&mut heap, &mut mem, "DH0:nothing", SHARED_LOCK),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn a_file_on_a_device_volume_is_opened_read_seeked_and_closed() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/nested.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 6).unwrap(), b"nested");
        assert_eq!(dos.seek(fh, 1, 0 /* current */).unwrap(), 6);
        assert_eq!(dos.read(fh, 100).unwrap(), b"content");
        assert_eq!(dos.name_from_fh(fh).unwrap(), "DH0:sub/nested.txt");
        assert!(dos.close(&mut heap, fh));
        assert!(dos.handles.is_empty());
    }

    #[test]
    fn current_dir_on_a_device_volume_makes_relative_names_resolve_there() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        let nested = dos.lock(&mut heap, &mut mem, "nested.txt", SHARED_LOCK);
        assert!(nested.is_ok(), "relative to the device current directory");
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(nested.unwrap())).unwrap(),
            "DH0:sub/nested.txt"
        );
        // ParentDir of the current directory (lock 0) is the root.
        let parent = dos.parent_dir(&mut heap, &mut mem, 0).unwrap();
        assert_ne!(parent, 0);
        assert_eq!(dos.name_from_lock(addr_from_bptr(parent)).unwrap(), "DH0:");
        let up = dos
            .parent_dir(&mut heap, &mut mem, addr_from_bptr(parent))
            .unwrap();
        assert_eq!(up, 0, "a volume root has no parent");
        // Leaving it for the start directory goes back to host paths.
        dos.current_dir(0).unwrap();
        assert!(dos.dev.cwd.is_none());
    }

    #[test]
    fn same_lock_tells_one_object_from_another_on_a_device_volume() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let a = dos
            .lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
            .unwrap();
        let b = dos
            .lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
            .unwrap();
        let c = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        let (a, b, c) = (addr_from_bptr(a), addr_from_bptr(b), addr_from_bptr(c));
        assert_eq!(dos.same_lock(a, b), crate::doslock::LOCK_SAME);
        assert_eq!(dos.same_lock(a, c), crate::doslock::LOCK_SAME_VOLUME);
        let dup = dos.dup_lock(&mut heap, &mut mem, a).unwrap();
        assert_eq!(
            dos.same_lock(a, addr_from_bptr(dup)),
            crate::doslock::LOCK_SAME
        );
    }

    #[test]
    fn a_file_written_through_the_dos_layer_reaches_the_disk() {
        let (mut dos, mut heap, mut mem, vol) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:new.txt", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, b"hello disk").unwrap(), 10);
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:new.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 64).unwrap(), b"hello disk");
        assert!(vol.borrow().writable());
    }

    #[test]
    fn reading_exactly_the_length_of_a_file_returns_all_of_it() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:exact.txt", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, b"hello from filetest\n").unwrap(), 20);
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:exact.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 20).unwrap(), b"hello from filetest\n");
    }

    #[test]
    fn a_program_on_a_device_volume_is_loaded_by_loadseg() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let hello =
            std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/hello")).unwrap();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:hello", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, &hello).unwrap(), hello.len());
        assert!(dos.close(&mut heap, fh));
        let seglist = dos
            .load_seg(&mut heap, &mut mem, "DH0:hello")
            .expect("a hunk executable on the volume loads");
        assert_ne!(seglist, 0);
        assert_eq!(
            dos.load_seg(&mut heap, &mut mem, "DH0:readme.txt"),
            Err(crate::dosfile::ERROR_OBJECT_WRONG_TYPE),
            "a file that is not an executable is refused"
        );
        assert_eq!(
            dos.load_seg(&mut heap, &mut mem, "DH0:nothing"),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    fn examined(dos: &mut DosState, heap: &mut GuestHeap, mem: &mut FlatMemory, name: &str) {
        let lock = dos.lock(heap, mem, name, SHARED_LOCK).unwrap();
        dos.examine(mem, addr_from_bptr(lock), FIB).unwrap();
        dos.unlock(heap, addr_from_bptr(lock));
    }

    #[test]
    fn a_directory_is_created_renamed_and_deleted_by_name() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let lock = dos.create_dir(&mut heap, &mut mem, "DH0:made").unwrap();
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
            "DH0:made"
        );
        dos.unlock(&mut heap, addr_from_bptr(lock));
        assert_eq!(
            dos.create_dir(&mut heap, &mut mem, "DH0:made"),
            Err(crate::dosfile::ERROR_OBJECT_EXISTS)
        );

        dos.rename("DH0:made", "DH0:sub/moved").unwrap();
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:made", SHARED_LOCK)
                .is_err()
        );
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:sub/moved", SHARED_LOCK)
                .is_ok()
        );

        // `sub` is not empty any more, and `moved` is held by the lock above.
        assert_eq!(dos.delete_file("DH0:sub"), Err(216));
        assert_eq!(dos.delete_file("DH0:sub/moved"), Err(202));
    }

    #[test]
    fn deleting_a_released_file_removes_it() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        dos.delete_file("DH0:readme.txt").unwrap();
        assert_eq!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn a_rename_between_a_device_volume_and_a_host_one_is_refused() {
        let (mut dos, _, _, _) = mounted(true);
        assert_eq!(dos.rename("DH0:readme.txt", "SYS:readme.txt"), Err(215));
        assert_eq!(dos.rename("SYS:readme.txt", "DH0:readme.txt"), Err(215));
    }

    #[test]
    fn protection_comment_and_date_are_set_and_read_back_through_examine() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        crate::dosprotect::set_protection(&dos, "DH0:readme.txt", 0x10).unwrap();
        dos.dev_set_comment("DH0:readme.txt", b"a note")
            .unwrap()
            .unwrap();
        // days, minutes, ticks of a DateStamp at 0x1_7000.
        for (i, v) in [9000u32, 600, 100].iter().enumerate() {
            mem.write_u32(0x1_7000 + 4 * i as u32, *v);
        }
        crate::dossetfiledate::set_file_date(&dos, &mem, "DH0:readme.txt", 0x1_7000).unwrap();

        examined(&mut dos, &mut heap, &mut mem, "DH0:readme.txt");
        assert_eq!(mem.read_u32(FIB + 116), 0x10, "fib_Protection");
        assert_eq!(cstr(&mem, FIB + 144), "a note", "fib_Comment is a C string");
        assert_eq!(mem.read_u32(FIB + 132), 9000, "fib_Date days");
        assert_eq!(mem.read_u32(FIB + 136), 600);
        assert_eq!(mem.read_u32(FIB + 140), 100);
    }

    #[test]
    fn a_handle_opened_again_by_packet_lets_go_of_its_first_file() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let fh = dos.alloc_file_handle(&mut heap, &mut mem, false).unwrap();
        dos.open_into_handle(fh, 0, "DH0:readme.txt", MODE_OLDFILE)
            .unwrap();
        assert_eq!(dos.delete_file("DH0:readme.txt"), Err(202), "in use");
        dos.open_into_handle(fh, 0, "DH0:sub/nested.txt", MODE_OLDFILE)
            .unwrap();
        dos.delete_file("DH0:readme.txt").unwrap();
        assert!(dos.dev_end(fh));
        assert!(!dos.dev_end(fh));
        dos.delete_file("DH0:sub/nested.txt").unwrap();
    }

    #[test]
    fn what_changes_on_a_device_volume_is_dated_now() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        // Allows for the test running over midnight.
        let dated = |dos: &mut DosState, heap: &mut _, mem: &mut FlatMemory, name: &str| {
            examined(dos, heap, mem, name);
            let days = mem.read_u32(FIB + 132) as i32;
            (0..=1).contains(&(crate::dosdate::now_as_datestamp().0 - days))
        };
        assert!(!dated(&mut dos, &mut heap, &mut mem, "DH0:sub/nested.txt"));

        let fh = dos
            .open(&mut heap, &mut mem, "DH0:sub/new", MODE_NEWFILE)
            .unwrap();
        assert!(dos.close(&mut heap, addr_from_bptr(fh)));
        assert!(dated(&mut dos, &mut heap, &mut mem, "DH0:sub/new"));
        assert!(
            dated(&mut dos, &mut heap, &mut mem, "DH0:sub"),
            "the directory it was created in"
        );

        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert!(!dated(&mut dos, &mut heap, &mut mem, "DH0:readme.txt"));
        dos.write(fh, b"x").unwrap();
        assert!(dos.close(&mut heap, fh));
        assert!(dated(&mut dos, &mut heap, &mut mem, "DH0:readme.txt"));

        let dir = dos.create_dir(&mut heap, &mut mem, "DH0:made").unwrap();
        dos.unlock(&mut heap, addr_from_bptr(dir));
        assert!(dated(&mut dos, &mut heap, &mut mem, "DH0:made"));
    }

    #[test]
    fn the_owner_is_kept_on_the_disk_and_read_back_through_examine() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        dos.dev_set_owner("DH0:readme.txt", 0x0123_4567)
            .unwrap()
            .unwrap();
        examined(&mut dos, &mut heap, &mut mem, "DH0:readme.txt");
        assert_eq!(mem.read_u16(FIB + 224), 0x0123, "fib_OwnerUID");
        assert_eq!(mem.read_u16(FIB + 226), 0x4567, "fib_OwnerGID");
        assert_eq!(
            dos.dev_set_owner("DH0:nothing", 1),
            Some(Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND))
        );
        assert_eq!(dos.dev_set_owner("SYS:readme.txt", 1), None);

        let (dos, _, _, _) = mounted(false);
        assert_eq!(
            dos.dev_set_owner("DH0:readme.txt", 1),
            Some(Err(crate::dosfile::ERROR_DISK_WRITE_PROTECTED))
        );
    }

    #[test]
    fn a_refused_current_dir_leaves_the_device_current_directory_alone() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        // A host lock on a volume that does not exist can't be entered.
        dos.locks.insert(
            0xDEAD0,
            crate::doslock::LockEntry {
                host_path: std::path::PathBuf::new(),
                amiga_path: "NOSUCH:".to_string(),
                access: SHARED_LOCK,
            },
        );
        assert!(dos.current_dir(0xDEAD0).is_err());
        assert!(dos.dev.cwd.is_some(), "the process stayed where it was");
        assert!(
            dos.lock(&mut heap, &mut mem, "nested.txt", SHARED_LOCK)
                .is_ok()
        );
    }

    #[test]
    fn a_bare_colon_is_the_root_of_the_device_volume_the_process_is_on() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        let lock = dos
            .lock(&mut heap, &mut mem, ":readme.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
            "DH0:readme.txt"
        );
    }

    #[test]
    fn info_with_no_lock_describes_the_device_volume_the_process_is_on() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert!(dos.dev_info(&mut heap, &mut mem, 0, 0x1_7000).is_none());
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        dos.dev_info(&mut heap, &mut mem, 0, 0x1_7000)
            .expect("the cwd is on a device volume")
            .unwrap();
        assert_eq!(mem.read_u32(0x1_7000 + 12), 2000, "id_NumBlocks");
    }

    #[test]
    fn set_file_size_on_a_device_file_shrinks_it() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_READWRITE)
                .unwrap(),
        );
        assert_eq!(dos.set_file_size(fh, 5, -1).unwrap(), 5);
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 100).unwrap(), b"hello");
    }

    #[test]
    fn opening_an_open_file_for_output_is_refused() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let _held = dos
            .open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
            .unwrap();
        assert_eq!(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_NEWFILE),
            Err(202)
        );
    }

    #[test]
    fn a_child_runtime_starts_in_the_parents_device_directory() {
        let (mut dos, mut heap, mut mem, vol) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        let (vol_index, handle) = dos.dev_cwd().unwrap();

        let mut child = DosState::new(None);
        child.mount_device_volume("DH0", vol).unwrap();
        child.dev_adopt_cwd(vol_index, handle);
        let mut child_heap = GuestHeap::new(0x1000, 0x1_0000);
        let mut child_mem = FlatMemory::new(0x2_0000);
        assert!(
            child
                .lock(&mut child_heap, &mut child_mem, "nested.txt", SHARED_LOCK)
                .is_ok()
        );
    }

    #[test]
    fn an_open_device_file_is_examined_locked_and_followed_to_its_parent() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/nested.txt", MODE_OLDFILE)
                .unwrap(),
        );
        dos.examine_fh(&mut mem, fh, FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "nested.txt");
        assert_eq!(mem.read_u32(FIB + 124), 14, "fib_Size");

        let dup = dos.dup_lock_from_fh(&mut heap, &mut mem, fh);
        assert_ne!(dup, 0);
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(dup)).unwrap(),
            "DH0:sub/nested.txt"
        );
        let parent = dos.parent_of_fh(&mut heap, &mut mem, fh);
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(parent)).unwrap(),
            "DH0:sub"
        );

        // A file in the root has the root for its parent; the root's own
        // handle has none.
        let top = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
                .unwrap(),
        );
        let root = dos.parent_of_fh(&mut heap, &mut mem, top);
        assert_eq!(dos.name_from_lock(addr_from_bptr(root)).unwrap(), "DH0:");
    }

    #[test]
    fn a_latin1_name_the_guest_passes_is_found_on_the_volume() {
        use crate::guestmem::guest_name;
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        // The test volume has a file whose name starts with the byte 0xE9.
        let by_bytes = guest_name(b"DH0:\xE9dit.txt");
        assert_eq!(by_bytes, "DH0:\u{e9}dit.txt", "read as Latin-1, not U+FFFD");
        let lock = dos.lock(&mut heap, &mut mem, &by_bytes, SHARED_LOCK);
        assert!(lock.is_ok(), "{lock:?}");
        // The same name as UTF-8 (a UTF-8 aware program) finds it too.
        let utf8 = guest_name("DH0:\u{e9}dit.txt".as_bytes());
        assert!(dos.lock(&mut heap, &mut mem, &utf8, SHARED_LOCK).is_ok());
        // And it can be opened and read by that name.
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, &by_bytes, MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 64).unwrap(), b"accented name");
    }

    #[test]
    fn a_decomposed_name_is_the_latin1_letter_on_the_disk() {
        // The three names of issue #529, as a macOS host lists them.
        assert_eq!(latin1_bytes("espan\u{303}a.country"), b"espa\xF1a.country");
        assert_eq!(
            latin1_bytes("o\u{308}sterreich.country"),
            b"\xF6sterreich.country"
        );
        assert_eq!(
            latin1_bytes("tu\u{308}rkiye.country"),
            b"t\xFCrkiye.country"
        );
        // Precomposed text is unchanged, and so is the capital.
        assert_eq!(latin1_bytes("espa\u{f1}a"), b"espa\xF1a");
        assert_eq!(latin1_bytes("A\u{30a}C\u{327}"), b"\xC5\xC7");
        // Each of the 53 pairs makes a letter of U+00C0..=U+00FF, once.
        let mut made = std::collections::HashSet::new();
        for (mark, bases, composed) in LATIN1_COMPOSITIONS {
            assert_eq!(bases.chars().count(), composed.chars().count());
            for base in bases.chars() {
                let bytes = latin1_bytes(&format!("{base}{mark}"));
                assert!(matches!(bytes[..], [0xC0..=0xFF]), "{base} {mark:?}");
                assert!(made.insert(bytes[0]), "{base} {mark:?}");
            }
        }
        assert_eq!(made.len(), 53);
        // A mark that makes no Latin-1 letter with its base is beyond Latin-1
        // (the whole name goes as UTF-8), and a mark joins one letter only.
        assert_eq!(latin1_bytes("x\u{303}"), "x\u{303}".as_bytes());
        assert_eq!(
            latin1_bytes("e\u{301}\u{301}"),
            "e\u{301}\u{301}".as_bytes()
        );
        assert_eq!(latin1_bytes("\u{301}e"), "\u{301}e".as_bytes());
        assert_eq!(latin1_bytes("\u{178}"), "\u{178}".as_bytes());
    }

    #[test]
    fn a_decomposed_name_finds_and_creates_the_latin1_one_on_the_volume() {
        // The test volume has a file whose name starts with the byte 0xE9.
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let found = dos.lock(&mut heap, &mut mem, "DH0:e\u{301}dit.txt", SHARED_LOCK);
        assert!(found.is_ok(), "{found:?}");
        // The path recorded for it is the disk's spelling, not the caller's.
        assert_eq!(
            dos.dev_canonical_name("DH0:e\u{301}dit.txt").as_deref(),
            Some("DH0:\u{e9}dit.txt")
        );
        // A new file made under a decomposed name is listed precomposed.
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let made = dos.open(
            &mut heap,
            &mut mem,
            "DH0:espan\u{303}a.country",
            MODE_NEWFILE,
        );
        dos.close(&mut heap, addr_from_bptr(made.expect("made")));
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:espa\u{f1}a.country", SHARED_LOCK)
                .is_ok()
        );
    }

    #[test]
    fn progdir_on_a_device_volume_is_the_programs_directory() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert!(
            dos.lock(&mut heap, &mut mem, "PROGDIR:nested.txt", SHARED_LOCK)
                .is_err(),
            "no program directory yet"
        );
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        assert!(dos.dev_set_progdir(addr_from_bptr(sub)));
        let lock = dos
            .lock(&mut heap, &mut mem, "PROGDIR:nested.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
            "DH0:sub/nested.txt"
        );
        // A host lock is not a device directory.
        assert!(!dos.dev_set_progdir(0xBEEF0));
    }

    #[test]
    fn a_device_volume_is_inhibited_formatted_and_uninhibited() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        assert!(
            dos.dev_inhibit("NOPE:", true).is_none(),
            "not a device volume"
        );
        assert!(
            dos.dev_inhibit("DH0", true).is_none(),
            "the colon is part of the name"
        );
        // Anything after the colon is ignored: it acts on the device.
        assert_eq!(dos.dev_inhibit("DH0:sub", false), Some(Ok(())));

        // Format has to be inhibited, as the autodoc says.
        assert_eq!(dos.dev_format("DH0:", "Fresh", 0x444F_5301), Some(Err(202)));

        assert_eq!(dos.dev_inhibit("dh0:", true), Some(Ok(())));
        assert_eq!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK),
            Err(225),
            "an inhibited volume is not a DOS disk"
        );
        assert_eq!(
            dos.dev_format("DH0:", "Fresh", 0x4142_4344),
            Some(Err(225)),
            "a type that isn't DOS\\0 to DOS\\7"
        );
        assert_eq!(dos.dev_format("DH0:", "Fresh", 0x444F_5301), Some(Ok(())));
        assert_eq!(dos.dev_inhibit("DH0:", false), Some(Ok(())));

        // The old files are gone, and the volume is called what it was given.
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
                .is_err()
        );
        let root = dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap();
        dos.examine(&mut mem, addr_from_bptr(root), FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "Fresh");
        assert!(
            dos.ex_next(&mut mem, addr_from_bptr(root), FIB).is_err(),
            "empty"
        );
    }

    #[test]
    fn a_lock_from_before_a_format_fails_cleanly_and_can_still_be_released() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let old = addr_from_bptr(
            dos.lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
                .unwrap(),
        );
        assert_eq!(dos.dev_inhibit("DH0:", true), Some(Ok(())));
        assert_eq!(dos.dev_format("DH0:", "Fresh", 0x444F_5301), Some(Ok(())));
        assert_eq!(dos.dev_inhibit("DH0:", false), Some(Ok(())));

        // The lock was on a directory of the old filesystem: it answers with
        // an error, and a new lock is not mistaken for it.
        assert!(dos.examine(&mut mem, old, FIB).is_err());
        let fresh = addr_from_bptr(dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap());
        assert!(dos.examine(&mut mem, fresh, FIB).is_ok());
        assert!(
            dos.examine(&mut mem, old, FIB).is_err(),
            "still the old one"
        );
        dos.unlock(&mut heap, old);
        assert!(dos.dev.locks.contains_key(&fresh) && !dos.dev.locks.contains_key(&old));
    }

    #[test]
    fn relabel_renames_the_volume_and_a_read_only_one_refuses() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        assert_eq!(dos.dev_relabel("DH0:", "Work"), Some(Ok(())));
        let root = dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap();
        dos.examine(&mut mem, addr_from_bptr(root), FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "Work");
        assert!(dos.dev_relabel("NOPE:", "x").is_none());

        let (dos_ro, ..) = mounted(false);
        assert_eq!(dos_ro.dev_relabel("DH0:", "Work"), Some(Err(214)));
        assert_eq!(dos_ro.dev_inhibit("DH0:", true), Some(Ok(())));
        assert_eq!(dos_ro.dev_format("DH0:", "X", 0x444F_5301), Some(Err(214)));
    }

    /// Though the second directory of the assign has something of that name.
    #[test]
    fn what_is_made_on_an_assign_is_told_of_where_it_is() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        for dir in ["DH0:one", "DH0:two", "DH0:two/dir"] {
            let lock = dos.create_dir(&mut heap, &mut mem, dir).unwrap();
            dos.unlock(&mut heap, addr_from_bptr(lock));
        }
        let make = |dos: &mut DosState, heap: &mut GuestHeap, mem: &mut FlatMemory, name: &str| {
            let file = dos.open(heap, mem, name, MODE_READWRITE).unwrap();
            dos.close(heap, addr_from_bptr(file));
        };
        make(&mut dos, &mut heap, &mut mem, "DH0:two/file");
        let targets = vec!["DH0:one".to_string(), "DH0:two".to_string()];
        dos.vfs.as_mut().unwrap().set_assign("A", targets);
        for (request, dir) in [(8, "DH0:one"), (16, "DH0:two")] {
            dos.notify.start(request, Place::on_image(dir), false);
        }
        make(&mut dos, &mut heap, &mut mem, "A:file");
        assert_eq!(dos.notify.take_pending(), [8], "Open");
        dos.create_dir(&mut heap, &mut mem, "A:dir").unwrap();
        assert_eq!(dos.notify.take_pending(), [8], "CreateDir");
        // A request is for the first directory too.
        assert_eq!(
            dos.dev_first_name("A:other").as_deref(),
            Some("DH0:one/other")
        );
    }

    /// The filesystem goes to where the link leads, and then up.
    #[test]
    fn the_parent_of_a_soft_link_is_that_of_what_it_leads_to() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        for dir in ["DH0:other", "DH0:other/sub"] {
            dos.create_dir(&mut heap, &mut mem, dir).unwrap();
        }
        dos.dev_make_link_soft("DH0:softdir", "other/sub")
            .unwrap()
            .unwrap();
        for (path, follow, real) in [
            ("DH0:softdir//x", false, "DH0:other/x"),
            ("DH0:softdir//", false, "DH0:other"),
            ("DH0:softdir/x", false, "DH0:other/sub/x"),
            ("DH0:softdir/none/none//x", false, "DH0:other/sub/none/x"),
            ("DH0:softdir", false, "DH0:softdir"),
            ("DH0:softdir/", false, "DH0:softdir"),
            ("DH0:softdir", true, "DH0:other/sub"),
            ("DH0:", true, "DH0:"),
        ] {
            assert_eq!(
                dos.dev_real_place(path, follow),
                Place::on_image(real),
                "{path}"
            );
        }
        for (request, dir) in [(8, "DH0:other"), (16, "DH0:")] {
            dos.notify.start(request, Place::on_image(dir), false);
        }
        dos.create_dir(&mut heap, &mut mem, "DH0:softdir//x")
            .unwrap();
        assert_eq!(dos.notify.take_pending(), [8]);
    }

    #[test]
    fn an_assign_onto_a_device_volume_goes_where_its_target_does() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let vfs = dos.vfs.as_mut().unwrap();
        vfs.set_assign("C", vec!["DH0:sub".to_string()]);
        vfs.set_assign("TOOLS", vec!["c:".to_string()]); // an assign onto an assign
        vfs.set_assign("HOSTCOPY", vec!["SYS:".to_string()]); // an ordinary host assign

        for name in ["C:nested.txt", "c:nested.txt", "TOOLS:nested.txt"] {
            let lock = dos.lock(&mut heap, &mut mem, name, SHARED_LOCK);
            let lock = lock.unwrap_or_else(|e| panic!("{name}: error {e}"));
            assert_eq!(
                dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
                "DH0:sub/nested.txt",
                "{name}"
            );
        }
        assert_eq!(
            dos.dev_canonical_name("C:nested.txt").as_deref(),
            Some("DH0:sub/nested.txt")
        );
        assert_eq!(dos.dev_canonical_name("C:").as_deref(), Some("DH0:sub"));

        // A file is opened through it, and a host assign is left alone.
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "C:nested.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 64).unwrap(), b"nested content");
        // A multi-assign is searched in order, on the image and the host, and
        // leads to its first directory for what isn't there.
        let on_host = format!("volamos-only-host-{}.txt", std::process::id());
        let host_file = std::env::temp_dir().join(&on_host);
        std::fs::write(&host_file, "host").unwrap();
        let vfs = dos.vfs.as_mut().unwrap();
        vfs.set_assign("MULTI", vec!["DH0:sub".to_string(), "SYS:".to_string()]);
        assert_eq!(
            dos.dev_canonical_name("MULTI:nested.txt").as_deref(),
            Some("DH0:sub/nested.txt")
        );
        assert!(
            dos.dev_canonical_name(&format!("MULTI:{on_host}"))
                .is_none()
        );
        std::fs::remove_file(host_file).unwrap();
        assert_eq!(
            dos.dev_canonical_name("MULTI:none").as_deref(),
            Some("DH0:sub/none")
        );
        assert!(dos.dev_canonical_name("HOSTCOPY:x").is_none());
        assert!(dos.dev_canonical_name("NOSUCH:x").is_none());
    }

    #[test]
    fn an_assign_loop_or_a_dead_end_is_not_a_device_name() {
        let (dos, ..) = {
            let (mut dos, heap, mem, vol) = mounted(false);
            let vfs = dos.vfs.as_mut().unwrap();
            vfs.set_assign("A", vec!["B:".to_string()]);
            vfs.set_assign("B", vec!["A:".to_string()]);
            vfs.set_assign("GONE", vec!["NOWHERE:".to_string()]);
            (dos, heap, mem, vol)
        };
        assert!(dos.dev_canonical_name("A:x").is_none(), "a loop ends");
        assert!(dos.dev_canonical_name("GONE:x").is_none());
    }

    #[test]
    fn a_read_only_volume_refuses_to_change_anything() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert_eq!(dos.create_dir(&mut heap, &mut mem, "DH0:x"), Err(214));
        assert_eq!(dos.delete_file("DH0:readme.txt"), Err(214));
        assert_eq!(dos.rename("DH0:readme.txt", "DH0:y"), Err(214));
        assert_eq!(
            crate::dosprotect::set_protection(&dos, "DH0:readme.txt", 0),
            Err(214)
        );
    }

    #[test]
    fn a_read_only_volume_refuses_to_create_a_file() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert_eq!(
            dos.open(&mut heap, &mut mem, "DH0:new.txt", MODE_NEWFILE),
            Err(214)
        );
    }

    #[test]
    fn a_name_longer_than_a_bstr_is_line_too_long() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let long = format!("DH0:{}", "x".repeat(300));
        assert_eq!(
            dos.lock(&mut heap, &mut mem, &long, SHARED_LOCK),
            Err(ERROR_LINE_TOO_LONG)
        );
    }

    #[test]
    fn mounting_a_name_twice_is_an_error() {
        let (mut dos, _, _, vol) = mounted(false);
        assert!(dos.mount_device_volume("dh0", vol).is_err());
    }

    #[test]
    fn mounting_under_the_name_of_a_host_volume_is_an_error() {
        let (mut dos, _, _, vol) = mounted(false);
        let refused = dos.mount_device_volume("sys", vol).unwrap_err();
        assert!(refused.contains("already a volume or assign"), "{refused}");
    }

    #[test]
    fn a_read_longer_than_one_packet_moves_returns_the_whole_request() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let data: Vec<u8> = (0..MAX_TRANSFER * 2 + 100).map(|i| i as u8).collect();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:long.dat", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, &data).unwrap(), data.len());
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:long.dat", MODE_OLDFILE)
                .unwrap(),
        );
        // Short of the end of the file, a Read returns all it was asked for.
        let most = dos.read(fh, data.len() - 50).unwrap();
        assert_eq!(most, data[..data.len() - 50]);
        // Only the end of the file makes it short.
        assert_eq!(
            dos.read(fh, MAX_TRANSFER * 3).unwrap(),
            data[data.len() - 50..]
        );
        assert!(dos.read(fh, 10).unwrap().is_empty());
    }

    #[test]
    fn a_file_whose_handle_the_volume_dropped_fails_instead_of_reading_as_empty() {
        let (mut dos, mut heap, mut mem, vol) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
                .unwrap(),
        );
        // INHIBIT and back, as a format through the shared volume does.
        let mut s = Scratch::new(0);
        vol.borrow_mut()
            .execute(action::INHIBIT, [1, 0, 0, 0, 0, 0, 0], &mut s);
        vol.borrow_mut().execute(action::INHIBIT, [0; 7], &mut s);
        assert_eq!(
            dos.read(fh, 10),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
        assert_eq!(
            dos.write(fh, b"x"),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn a_read_only_volume_opens_an_existing_file_readwrite_and_fails_the_write() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_READWRITE)
                .expect("an existing file opens, as on a write-protected floppy"),
        );
        assert_eq!(dos.read(fh, 5).unwrap(), b"hello");
        assert_eq!(dos.write(fh, b"x"), Err(214));
        assert_eq!(
            dos.open(&mut heap, &mut mem, "DH0:absent.txt", MODE_READWRITE),
            Err(214)
        );
    }

    #[test]
    fn a_name_on_a_device_volume_is_never_resolved_as_a_host_path() {
        use crate::vfs::{ResolveMode, VfsError};
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let resolve = |dos: &DosState, name: &str| {
            dos.vfs
                .as_ref()
                .unwrap()
                .resolve(name, ResolveMode::ParentMustExist)
        };
        // By volume name, wherever the process is.
        let refused = resolve(&dos, "dh0:readme.txt").unwrap_err();
        assert!(matches!(refused, VfsError::DeviceVolume { .. }));
        assert_eq!(
            crate::dosfile::map_vfs_error(&refused),
            crate::dosfile::ERROR_ACTION_NOT_KNOWN
        );
        assert!(resolve(&dos, "anything").is_ok(), "the cwd is a host one");

        // And by a relative name or a bare colon, once the current
        // directory is on the volume: the host directory the process left
        // is not where those are.
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        for name in ["anything", "", ":anything", "#?"] {
            assert!(
                matches!(resolve(&dos, name), Err(VfsError::DeviceVolume { .. })),
                "{name:?}"
            );
        }
        assert!(
            resolve(&dos, "SYS:anything").is_ok(),
            "a host volume by name"
        );

        dos.current_dir(0).unwrap();
        assert!(
            resolve(&dos, "anything").is_ok(),
            "back on a host directory"
        );
    }

    #[test]
    fn a_device_lock_has_a_host_path_nothing_on_the_host_can_be_found_by() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let root = dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap();
        let host_path = dos.locks[&addr_from_bptr(root)].host_path.clone();
        assert!(std::fs::metadata(&host_path).is_err());
        // Nor by a name joined to it, which from an empty path would be a
        // file in the host process's own directory.
        assert!(std::fs::metadata(host_path.join(".")).is_err());
        assert!(std::fs::read_dir(host_path.join(".")).is_err());
    }

    #[test]
    fn system_is_told_the_device_directory_the_caller_is_in_when_it_calls() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let program = std::env::temp_dir().join(format!("volamos-devcwd-{}", std::process::id()));
        std::fs::write(&program, b"").unwrap();
        let command = format!("SYS:{}", program.file_name().unwrap().to_str().unwrap());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = seen.clone();
        dos.system_runner = Some(Box::new(move |req| {
            record.borrow_mut().push(req.device_cwd);
            0
        }));

        assert_eq!(dos.system(&command, true, &HashMap::new()), 0);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        assert_eq!(dos.system(&command, true, &HashMap::new()), 0);
        std::fs::remove_file(&program).unwrap();

        let seen = seen.borrow();
        assert_eq!(seen[0], None, "the caller was on a host directory");
        assert_eq!(seen[1], dos.dev_cwd());
        assert!(seen[1].is_some());
    }

    #[test]
    fn a_soft_link_made_with_makelink_is_followed_and_read_back() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        dos.make_link_soft("DH0:sub/via", "nested.txt").unwrap();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/via", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 100).unwrap(), b"nested content");
        dos.close(&mut heap, fh);
        // `ReadLink` gives the path as stored.
        let dir = addr_from_bptr(
            dos.lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
                .unwrap(),
        );
        assert_eq!(dos.read_link(dir, "via").unwrap(), b"nested.txt");
        assert_eq!(
            dos.read_link(dir, "nested.txt"),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
        // Deleting it takes the link, not the file.
        dos.delete_file("DH0:sub/via").unwrap();
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:sub/nested.txt", SHARED_LOCK)
                .is_ok()
        );
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:sub/via", SHARED_LOCK)
                .is_err()
        );
    }

    #[test]
    fn a_hard_link_made_with_makelink_is_the_file_and_must_stay_on_its_volume() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let target = addr_from_bptr(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
                .unwrap(),
        );
        dos.make_link_hard("DH0:sub/hard", target).unwrap();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/hard", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 100).unwrap(), b"hello, pktvol");
        dos.close(&mut heap, fh);
        // A link from the host into the image, or from the image onto a
        // lock of the host's, has no one volume to point into.
        assert_eq!(
            dos.make_link_hard("SYS:volamos-link-test", target),
            Err(crate::dosfile::ERROR_OBJECT_WRONG_TYPE)
        );
    }

    #[test]
    fn metadata_set_through_a_link_is_the_targets() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let target = dos
            .lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
            .unwrap();
        dos.make_link_hard("DH0:sub/hard", addr_from_bptr(target))
            .unwrap();
        dos.make_link_soft("DH0:soft", "readme.txt").unwrap();
        for (link, owner, prot) in [
            ("DH0:sub/hard", 0x0001_0002, 0x10),
            ("DH0:soft", 0x0003_0004, 0x20),
        ] {
            dos.dev_set_owner(link, owner).unwrap().unwrap();
            crate::dosprotect::set_protection(&dos, link, prot).unwrap();
            for name in ["DH0:readme.txt", "DH0:sub/hard", "DH0:soft"] {
                examined(&mut dos, &mut heap, &mut mem, name);
                assert_eq!(mem.read_u32(FIB + 224), owner, "{name} via {link}");
                assert_eq!(mem.read_u32(FIB + 116), prot, "{name} via {link}");
            }
            // The hard link's entry in its directory agrees.
            let sub = addr_from_bptr(
                dos.lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
                    .unwrap(),
            );
            let entries = dos.dev_list_dir(sub).unwrap().unwrap();
            let hard = entries.iter().find(|e| e.name == "hard").unwrap();
            assert_eq!((hard.owner, hard.protection), (owner, prot));
            dos.unlock(&mut heap, sub);
        }
    }

    #[test]
    fn a_link_cant_be_made_on_a_read_only_image() {
        let (mut dos, _, _, _) = mounted(false);
        assert_eq!(
            dos.make_link_soft("DH0:l", "readme.txt"),
            Err(err::WRITE_PROTECTED as i32)
        );
    }

    #[test]
    fn a_volume_is_reached_by_its_label_as_well_as_its_mount_name() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        // The disk is labelled `TestVol`.
        let by_label = dos
            .lock(&mut heap, &mut mem, "testvol:readme.txt", SHARED_LOCK)
            .expect("the label names the volume, in either case");
        // The canonical name is still the mount name.
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(by_label)).unwrap(),
            "DH0:readme.txt"
        );
        // After `Relabel` the new label is the name, the old label is not, and
        // the mount name still is.
        assert_eq!(dos.dev_relabel("DH0:", "Work"), Some(Ok(())));
        assert!(
            dos.lock(&mut heap, &mut mem, "Work:readme.txt", SHARED_LOCK)
                .is_ok()
        );
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
                .is_ok()
        );
        assert!(!dos.names_device_volume("TestVol:readme.txt"));
        assert!(dos.names_device_volume("Work:"));
    }

    #[test]
    fn a_host_volume_or_assign_keeps_a_name_a_label_would_take() {
        let (mut dos, _, _, _) = mounted(true);
        // `SYS:` is a host volume.
        assert_eq!(dos.dev_relabel("DH0:", "SYS"), Some(Ok(())));
        assert!(!dos.names_device_volume("SYS:"), "the host's SYS: wins");
        assert!(dos.names_device_volume("DH0:"));
        // And a guest's assign of that name.
        assert_eq!(dos.dev_relabel("DH0:", "Mine"), Some(Ok(())));
        assert!(dos.names_device_volume("Mine:"));
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("Mine", vec!["SYS:".to_string()]);
        assert!(!dos.names_device_volume("Mine:"), "an assign wins");
    }

    #[test]
    fn a_label_is_refused_by_the_host_resolver_like_a_mount_name() {
        let (mut dos, _, _, _) = mounted(true);
        let probe = |dos: &DosState, name: &str| {
            dos.vfs
                .as_ref()
                .unwrap()
                .resolve_with_amiga_path(name, crate::vfs::ResolveMode::MustExist)
        };
        assert!(matches!(
            probe(&dos, "TestVol:x"),
            Err(crate::vfs::VfsError::DeviceVolume { .. })
        ));
        // Relabel moves the name.
        assert_eq!(dos.dev_relabel("DH0:", "Work"), Some(Ok(())));
        dos.dev_sync_vfs();
        assert!(matches!(
            probe(&dos, "Work:x"),
            Err(crate::vfs::VfsError::DeviceVolume { .. })
        ));
        assert!(!matches!(
            probe(&dos, "TestVol:x"),
            Err(crate::vfs::VfsError::DeviceVolume { .. })
        ));
    }

    #[test]
    fn labels_compare_with_the_international_case_rules() {
        assert!(latin1_eq_ignore_case(b"\xC4pfel", b"\xE4PFEL"));
        assert!(
            !latin1_eq_ignore_case(b"\xD7", b"\xF7"),
            "x and division stay apart"
        );
        assert!(!latin1_eq_ignore_case(b"abc", b"abcd"));
    }
}
