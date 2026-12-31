//! `dos.library` `StartNotify`/`EndNotify`.
//!
//! A `struct NotifyRequest` asks to be told, by a signal (`NRF_SEND_SIGNAL`)
//! or a message (`NRF_SEND_MESSAGE`), when a file or directory changes. That is
//! up to the filesystem.
//!
//! # On a handler's volume
//!
//! What Kickstart 3.1 and 3.2 do (measured with `fixtures/dircalls notify`):
//!
//! - `StartNotify` sets `nr_Handler` to the handler's port and `nr_FullName` to
//!   a whole name, then sends `ACTION_ADD_NOTIFY`. The whole name is the pointer
//!   `nr_Name` itself if that begins with a device, a volume or a colon. A name
//!   on an assign or relative to the current directory is made whole with what
//!   `NameFromLock` gives; of an assign to several directories only the first is
//!   tried. If it fails `nr_FullName` is 0, but `nr_Handler` stays.
//! - Soft links aren't followed: the handler's 233 is the caller's.
//! - `EndNotify` sends `ACTION_REMOVE_NOTIFY` to `nr_Handler`, replies to the
//!   messages of the request that are still at `nr_Port`, and frees the whole
//!   name if it was made.
//!
//! # On the runtime's own volumes
//!
//! `StartNotify` puts the request in a list ([`Notify`]) with the [`Place`] it
//! names, which need not exist, and the calls that change something say so
//! ([`DosState::changed`]). As the call ends [`deliver`] sends the messages and
//! signals. Which changes count is what Kickstart 3.2's FFS does
//! (`fixtures/notifies`, measured there, on 3.1's and on both `RAM:`s, which tell
//! of less):
//!
//! - A file that was made, emptied or written to counts when it is closed.
//!   Deleting, renaming, making a directory or a link, and setting the
//!   protection, comment, date or owner count at once.
//! - Told is who watches the object, by any of its hard links, and who watches
//!   the directory it is in, but nobody further up. A rename is a change of both
//!   names, so a directory hears of one within it twice.
//! - A change through a soft link is one of what it leads to; who watches the
//!   link isn't told.
//! - With `NRF_WAIT_REPLY`, changes before the reply make one more message after
//!   it. `NRF_MAGIC` is set meanwhile.
//!
//! Where that FFS looks at the disk block and not the name, this goes by the
//! name: a request for `dir/file` isn't told of the file any more once `dir` is
//! renamed, and one for a soft link is told when the link is made or deleted. A
//! new size counts, as the AmigaDOS Manual says and `RAM:` does. And the messages
//! that are at the port still go with `EndNotify`, as on `RAM:`: FFS writes a
//! wrong `nm_Code`, so that `EndNotify` doesn't know them.
//!
//! The list is shared with the programs that `System()` and `Execute()` start,
//! which run beside this one with memory of their own, so their changes are told
//! of when they are back. What another program on the host changes is not
//! noticed.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{DosState, ERROR_DEVICE_NOT_MOUNTED, HostHandle};
use crate::dosfilepkt::lock_name;
use crate::dossteps::{
    Flow, Search, Stop, Target, alloc, call, caught, find, free, once, packet, release,
    released_if_failed,
};
use crate::execlist::{MP_MSGLIST, remove_impl, reply_msg};
use crate::guestmem::{guest_name, read_c_string, write_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;
use crate::vfs::{ResolveMode, VfsError};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

/// Packet types (`<dos/dosextens.h>`).
const ACTION_ADD_NOTIFY: u32 = 4097;
const ACTION_REMOVE_NOTIFY: u32 = 4098;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// `ERROR_ACTION_NOT_KNOWN` (`<dos/dos.h>`): what a handler without
/// notification, such as the console's, answers.
const ERROR_ACTION_NOT_KNOWN: i32 = crate::dosfile::ERROR_ACTION_NOT_KNOWN;

/// `struct NotifyRequest` (`<dos/notify.h>`).
const NR_NAME: u32 = 0;
const NR_FULL_NAME: u32 = 4;
const NR_FLAGS: u32 = 12;
const NR_PORT: u32 = 16;
/// `nr_Task` and `nr_SignalNum`, in the place of `nr_Port`.
const NR_TASK: u32 = 16;
const NR_SIGNAL_NUM: u32 = 20;
const NR_MSG_COUNT: u32 = 40;
const NR_HANDLER: u32 = 44;

/// In `nr_Flags`: a change is a message to `nr_Port`.
const NRF_SEND_MESSAGE: u32 = 1;
/// A change is a signal to `nr_Task`.
const NRF_SEND_SIGNAL: u32 = 2;
/// No second message before the reply to the first.
const NRF_WAIT_REPLY: u32 = 8;
/// A first message or signal at once.
const NRF_NOTIFY_INITIAL: u32 = 16;
/// The handler's own: there was a change since the message that has no reply.
const NRF_MAGIC: u32 = 0x8000_0000;

/// `struct NotifyMessage`, and what such a message has in the first two.
const NM_CLASS: u32 = 20;
const NM_CODE: u32 = 24;
const NM_NREQ: u32 = 26;
const NM_SIZE: u32 = 38;
const NOTIFY_CLASS: u32 = 0x4000_0000;
const NOTIFY_CODE: u16 = 0x1234;

/// The longest name `nr_FullName` is made of.
const MAX_FULL_NAME: u32 = 1024;

/// Where an object is, or would be: its host path, or its Amiga path on a disk
/// image. Names differ in more than their case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    /// As it is spelled.
    path: String,
    /// In lower case, and with the parts of it that `/` leaves out gone.
    key: String,
    image: bool,
}

impl Place {
    /// Without the links in its directories, and with `follow` the object's own.
    fn on_host(path: &Path, follow: bool) -> Self {
        let real = follow.then(|| path.canonicalize().ok()).flatten();
        let path = real.unwrap_or_else(|| {
            let there = path
                .ancestors()
                .skip(1)
                .find_map(|dir| Some((dir, dir.canonicalize().ok()?)));
            match there {
                Some((dir, real)) => real.join(path.strip_prefix(dir).unwrap_or(path)),
                None => path.to_path_buf(),
            }
        });
        let path = path.to_string_lossy().into_owned();
        Self {
            key: path.replace('\\', "/").to_lowercase(),
            path,
            image: false,
        }
    }

    /// Of `DH0:dir/file`.
    pub(crate) fn on_image(path: &str) -> Self {
        let (volume, rest) = path.split_once(':').unwrap_or(("", path));
        let mut parts: Vec<&str> = Vec::new();
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        for part in rest.split('/').filter(|_| !rest.is_empty()) {
            if part.is_empty() {
                parts.pop();
            } else {
                parts.push(part);
            }
        }
        let path = format!("{volume}:{}", parts.join("/"));
        Self {
            key: path.to_lowercase(),
            path,
            image: true,
        }
    }

    /// The key of the directory it is in.
    fn parent(&self) -> Option<&str> {
        match self.key.rfind('/') {
            // The host's own root, `/` or `c:/`.
            Some(at) if !self.image && matches!(self.key.as_bytes()[..at], [] | [.., b':']) => {
                (at + 1 < self.key.len()).then(|| &self.key[..=at])
            }
            Some(at) => Some(&self.key[..at]),
            None => {
                let root = self.key.find(':')? + 1;
                (root < self.key.len()).then(|| &self.key[..root])
            }
        }
    }
}

/// Whether a change is one for those who watch another hard link to the object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Links {
    Told,
    Ignored,
}

/// One request.
struct Watch {
    /// Which runtime's memory it is in ([`Notify::runtime`]).
    runtime: u32,
    request: u32,
    place: Place,
}

/// The requests of a program and those it was started by, and the changes they
/// have to be told of.
#[derive(Default)]
pub struct Watches {
    list: Vec<Watch>,
    /// Runtime and request, once for each message.
    pending: Vec<(u32, u32)>,
    runtimes: u32,
}

/// [`Watches`], as a program shares them with those it starts.
pub type SharedWatches = Rc<RefCell<Watches>>;

#[cfg(test)]
impl Watches {
    /// Makes `request`, of the program that was started first, one to tell.
    pub(crate) fn tell_first(&mut self, request: u32) {
        self.pending.push((0, request));
    }
}

/// The notification state of one runtime; part of [`DosState`].
#[derive(Default)]
pub(crate) struct Notify {
    watches: SharedWatches,
    runtime: u32,
    /// The messages that have no reply yet, and their requests: 0 for one that
    /// has ended.
    messages: HashMap<u32, u32>,
}

impl Notify {
    pub(crate) fn shared(&self) -> SharedWatches {
        self.watches.clone()
    }

    /// Shares the list of the program that started this one.
    pub(crate) fn join(&mut self, watches: &SharedWatches) {
        self.watches = watches.clone();
        let mut watches = watches.borrow_mut();
        watches.runtimes += 1;
        self.runtime = watches.runtimes;
    }

    /// Whether anyone watches anything.
    pub(crate) fn any(&self) -> bool {
        !self.watches.borrow().list.is_empty()
    }

    /// Whether [`deliver`] has something to do.
    pub(crate) fn pending(&self) -> bool {
        let watches = self.watches.borrow();
        watches.pending.iter().any(|&(to, _)| to == self.runtime)
    }

    pub(crate) fn start(&self, request: u32, place: Place, at_once: bool) {
        self.end(request);
        let mut watches = self.watches.borrow_mut();
        let runtime = self.runtime;
        watches.list.push(Watch {
            runtime,
            request,
            place,
        });
        if at_once {
            watches.pending.push((runtime, request));
        }
    }

    fn is_started(&self, request: u32) -> bool {
        let watches = self.watches.borrow();
        let own = (self.runtime, request);
        watches.list.iter().any(|w| (w.runtime, w.request) == own)
    }

    fn end(&self, request: u32) {
        let mut watches = self.watches.borrow_mut();
        let own = (self.runtime, request);
        watches.list.retain(|w| (w.runtime, w.request) != own);
        watches.pending.retain(|&pending| pending != own);
    }

    /// The requests to tell of a change, taken off the list.
    pub(crate) fn take_pending(&self) -> Vec<u32> {
        let mut watches = self.watches.borrow_mut();
        let pending = std::mem::take(&mut watches.pending);
        let (own, others): (Vec<_>, Vec<_>) =
            pending.into_iter().partition(|p| p.0 == self.runtime);
        watches.pending = others;
        own.into_iter().map(|(_, request)| request).collect()
    }
}

/// A program that has ended is told of nothing.
impl Drop for Notify {
    fn drop(&mut self) {
        let mut watches = self.watches.borrow_mut();
        watches.list.retain(|w| w.runtime != self.runtime);
        watches.pending.retain(|&(to, _)| to != self.runtime);
    }
}

impl DosState {
    /// What is at `place` changed: whoever watches it, or the directory it is
    /// in, is to be told. Nothing for `None`.
    pub(crate) fn changed(&self, place: &Option<Place>, links: Links) {
        let Some(place) = place else { return };
        let mut guard = self.notify.watches.borrow_mut();
        let watches = &mut *guard;
        for watch in &watches.list {
            let there = watch.place.key == place.key
                || place.parent() == Some(watch.place.key.as_str())
                || links == Links::Told && self.linked(&watch.place, place);
            if there {
                watches.pending.push((watch.runtime, watch.request));
            }
        }
    }

    /// [`Self::changed`] for a path on the host.
    pub(crate) fn changed_host(&self, path: &Path, links: Links) {
        if self.notify.any() {
            self.changed(&Some(Place::on_host(path, false)), links);
        }
    }

    /// [`Self::changed`] for the object that a path on the host leads to, through
    /// a soft link too.
    pub(crate) fn changed_host_object(&self, path: &Path) {
        if self.notify.any() {
            self.changed(&Some(Place::on_host(path, true)), Links::Told);
        }
    }

    /// [`Self::changed`] for a file by its Amiga path.
    pub(crate) fn changed_name(&self, name: &str) {
        if self.notify.any() {
            self.changed(&self.place_of(name, true), Links::Told);
        }
    }

    /// Whether two places are hard links to one object.
    fn linked(&self, a: &Place, b: &Place) -> bool {
        match (a.image, b.image) {
            (true, true) => {
                let object = self.dev_object_at(&a.path);
                object.is_some() && object == self.dev_object_at(&b.path)
            }
            #[cfg(unix)]
            (false, false) => {
                use std::os::unix::fs::MetadataExt;
                let object = |place: &Place| {
                    let meta = std::fs::symlink_metadata(&place.path).ok()?;
                    Some((meta.dev(), meta.ino()))
                };
                object(a).is_some_and(|a| Some(a) == object(b))
            }
            _ => false,
        }
    }

    /// Where the open file at `addr` is; `None` if it is not one, or nobody
    /// watches.
    pub(crate) fn place_of_file(&self, addr: u32) -> Option<Place> {
        if !self.notify.any() {
            return None;
        }
        match self.handles.get(&addr)? {
            HostHandle::HostFile { host_path, .. } => Some(Place::on_host(host_path, true)),
            HostHandle::Device { .. } => Some(Place::on_image(&self.dev_fh_path(addr)?)),
            _ => None,
        }
    }

    /// Where `name` is or would be, whether or not the directories to it exist;
    /// with `follow`, through a soft link. `None` if it is on no volume.
    fn place_of(&self, name: &str, follow: bool) -> Option<Place> {
        if let Some(path) = self.dev_first_name(name) {
            return Some(self.dev_real_place(&path, follow));
        }
        // A volume, an assign, the current directory or a parent is no link
        // itself, whatever the host has there.
        let up = name.trim_end_matches('/');
        let follow = follow || up.is_empty() || up.ends_with(':') || name.ends_with("//");
        let vfs = self.vfs.as_ref()?;
        let mut there = name;
        let mut missing = Vec::new();
        // How many more parts the parent steps (`//`) in what is missing undo.
        let mut undone = 0;
        loop {
            match vfs.resolve(there, ResolveMode::ParentMustExist) {
                Ok(mut path) => {
                    for _ in 0..undone {
                        path.pop();
                    }
                    path.extend(missing.iter().rev());
                    return Some(Place::on_host(&path, follow));
                }
                Err(VfsError::UnknownVolume { .. } | VfsError::AssignLoop { .. }) => return None,
                Err(_) => {
                    let (dir, last) = there.rsplit_once('/')?;
                    if last.is_empty() {
                        // But a slash at the end is none.
                        undone += u32::from(there.len() < name.len());
                    } else if undone > 0 {
                        undone -= 1;
                    } else {
                        missing.push(last);
                    }
                    there = dir;
                }
            }
        }
    }

    /// The whole name of `dir`, an assign (`LIBS:`) or `""` for the current
    /// directory, as `NameFromLock` gives it.
    fn whole_dir_name(&self, dir: &str) -> Option<String> {
        if let Some(path) = self.dev_canonical_name(dir) {
            return Some(path);
        }
        let vfs = self.vfs.as_ref()?;
        let found = vfs
            .resolve_with_amiga_path(dir, ResolveMode::MustExist)
            .ok()?;
        Some(self.name_on_volume(&found.amiga_path, &found.host_path))
    }
}

/// Sends the messages and signals of the changes there were.
pub(crate) fn deliver<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    for request in ctx.dos.notify.take_pending() {
        tell(ctx, request)?;
    }
    Ok(())
}

/// Tells of one change to what `request` is for.
fn tell<C: Cpu>(ctx: &mut HandlerContext<'_, C>, request: u32) -> Result<(), DispatchError> {
    let flags = ctx.mem.read_u32(request + NR_FLAGS);
    if flags & NRF_SEND_MESSAGE != 0 {
        let count = ctx.mem.read_u32(request + NR_MSG_COUNT);
        if flags & NRF_WAIT_REPLY != 0 && count != 0 {
            ctx.mem.write_u32(request + NR_FLAGS, flags | NRF_MAGIC);
            return Ok(());
        }
        let port = ctx.mem.read_u32(request + NR_PORT);
        // Without memory for it nobody is told, as a handler can't say so.
        let Ok(message) = ctx.heap.alloc(&mut *ctx.mem, NM_SIZE) else {
            return Ok(());
        };
        for at in 0..NM_SIZE {
            ctx.mem.write_u8(message + at, 0);
        }
        let handler = ctx.mem.read_u32(request + NR_HANDLER);
        ctx.mem
            .write_u32(message + crate::execlist::MN_REPLYPORT, handler);
        ctx.mem.write_u32(message + NM_CLASS, NOTIFY_CLASS);
        ctx.mem.write_u16(message + NM_CODE, NOTIFY_CODE);
        ctx.mem.write_u32(message + NM_NREQ, request);
        ctx.mem.write_u32(request + NR_MSG_COUNT, count + 1);
        ctx.dos.notify.messages.insert(message, request);
        crate::execlist::send_message(ctx, port, message, crate::execlist::NT_MESSAGE)?;
    } else if flags & NRF_SEND_SIGNAL != 0 {
        let task = ctx.mem.read_u32(request + NR_TASK);
        let bit = ctx.mem.read_u8(request + NR_SIGNAL_NUM) & 31;
        crate::exectask::signal_task(ctx, task, 1 << bit);
    }
    Ok(())
}

/// Whether `message`, which is being replied to, is one of [`tell`]'s, which
/// then has its reply: a change since makes the next message.
pub(crate) fn replied<C: Cpu>(ctx: &mut HandlerContext<'_, C>, message: u32) -> bool {
    let Some(request) = ctx.dos.notify.messages.remove(&message) else {
        return false;
    };
    let _ = ctx.heap.free(message);
    if request != 0 {
        let count = ctx.mem.read_u32(request + NR_MSG_COUNT).saturating_sub(1);
        ctx.mem.write_u32(request + NR_MSG_COUNT, count);
        let flags = ctx.mem.read_u32(request + NR_FLAGS);
        if flags & NRF_MAGIC != 0 {
            ctx.mem.write_u32(request + NR_FLAGS, flags & !NRF_MAGIC);
            let mut watches = ctx.dos.notify.watches.borrow_mut();
            watches.pending.push((ctx.dos.notify.runtime, request));
        }
    }
    true
}

/// `StartNotify` (`D1` = `struct NotifyRequest *`). `D0` = `DOSTRUE`/`DOSFALSE`,
/// with `IoErr()` set: what the handler of the name says, or [`start_here`].
fn start_notify_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let what = "StartNotify";
    let request = ctx.cpu.data_register(DataRegister(1));
    let name = match request {
        0 => Vec::new(),
        _ => read_c_string(ctx.mem, ctx.mem.read_u32(request + NR_NAME)),
    };
    let handled = request != 0
        && call(ctx, DOSFALSE, |ctx| {
            let target = match find(ctx, what, &name, Search::First) {
                Err(Stop::Elsewhere(_)) => return Err(Stop::Host),
                found => found?,
            };
            once(ctx, |ctx| {
                ctx.mem.write_u32(request + NR_HANDLER, target.port);
                // From an earlier use of the request, maybe.
                ctx.mem.write_u32(request + NR_FULL_NAME, 0);
                (0, 0)
            })?;
            let asked = add_notify(ctx, what, request, target, &name);
            let (result, error) = released_if_failed(ctx, what, target, asked)?;
            release(ctx, what, target)?;
            Ok((result, Some(error as i32)))
        })?;
    if handled {
        return Ok(());
    }
    let started = start_here(ctx, request, &name);
    ctx.dos.set_io_err(started.err().unwrap_or(0));
    let result = if started.is_ok() { DOSTRUE } else { DOSFALSE };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `StartNotify` on the runtime's own volumes.
fn start_here<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    request: u32,
    name: &[u8],
) -> Result<(), i32> {
    if request == 0 {
        return Err(ERROR_ACTION_NOT_KNOWN);
    }
    // For an `EndNotify` that is called all the same.
    ctx.mem.write_u32(request + NR_HANDLER, 0);
    ctx.mem.write_u32(request + NR_FULL_NAME, 0);
    let text = guest_name(name);
    let volume = text.split_once(':').map(|(volume, _)| volume);
    if text == "*"
        || volume.is_some_and(|volume| {
            ["CON", "RAW", "CONSOLE", "PIPE"]
                .iter()
                .any(|console| volume.eq_ignore_ascii_case(console))
        })
    {
        return Err(ERROR_ACTION_NOT_KNOWN);
    }
    let place = ctx
        .dos
        .place_of(&text, false)
        .ok_or(ERROR_DEVICE_NOT_MOUNTED)?;
    let port = ctx.dos.fs_port_addr(ctx.heap, ctx.mem)?;
    let assign = match volume {
        None => Some(String::new()),
        Some(volume) => {
            let vfs = ctx.dos.vfs.as_ref();
            vfs.is_some_and(|vfs| vfs.is_assign_name(volume))
                .then(|| format!("{volume}:"))
        }
    };
    let full = match assign.and_then(|dir| ctx.dos.whole_dir_name(&dir)) {
        Some(dir) => {
            let path = whole_name(crate::dosdev::latin1_bytes(&dir), name);
            let full = ctx
                .heap
                .alloc(&mut *ctx.mem, path.len() as u32 + 1)
                .map_err(|_| crate::dosfile::ERROR_NO_FREE_STORE)?;
            write_c_string(ctx.mem, full, &path);
            ctx.dos.handlers.full_names.insert(full);
            full
        }
        None => ctx.mem.read_u32(request + NR_NAME),
    };
    ctx.mem.write_u32(request + NR_HANDLER, port);
    ctx.mem.write_u32(request + NR_FULL_NAME, full);
    ctx.mem.write_u32(request + NR_MSG_COUNT, 0);
    let flags = ctx.mem.read_u32(request + NR_FLAGS) & !NRF_MAGIC;
    ctx.mem.write_u32(request + NR_FLAGS, flags);
    ctx.dos
        .notify
        .start(request, place, flags & NRF_NOTIFY_INITIAL != 0);
    Ok(())
}

/// `name`, which is on an assign or relative, with the whole name of that
/// directory, `dir`, in front.
fn whole_name(mut dir: Vec<u8>, name: &[u8]) -> Vec<u8> {
    if !dir.ends_with(b":") {
        dir.push(b'/');
    }
    let rest = name.iter().position(|&c| c == b':').map_or(0, |at| at + 1);
    dir.extend(&name[rest..]);
    dir
}

/// Sets `nr_FullName` and sends the request to the handler; its answer.
fn add_notify<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    request: u32,
    target: Target,
    name: &[u8],
) -> Flow<(u32, u32)> {
    let full = if target.lock == 0 {
        // It begins with a device or volume, or is on that of the current
        // directory.
        ctx.mem.read_u32(request + NR_NAME)
    } else {
        let fib = alloc(ctx, crate::doslock::FIB_SIZE)?;
        let dir = caught(lock_name(ctx, what, target.lock, MAX_FULL_NAME, fib))?;
        free(ctx, fib)?;
        let path = whole_name(dir.map_err(Stop::Dos)?, name);
        let full = alloc(ctx, path.len() as u32 + 1)?;
        once(ctx, |ctx| {
            write_c_string(ctx.mem, full, &path);
            ctx.dos.handlers.full_names.insert(full);
            (0, 0)
        })?;
        full
    };
    once(ctx, |ctx| {
        ctx.mem.write_u32(request + NR_FULL_NAME, full);
        (0, 0)
    })?;
    let args = [request, 0, 0, 0, 0, 0, 0];
    let sent = caught(packet(ctx, what, target.port, ACTION_ADD_NOTIFY, args, &[]))?;
    if !matches!(sent, Ok((result, _)) if result != 0) {
        once(ctx, |ctx| {
            forget_full_name(ctx, request);
            ctx.mem.write_u32(request + NR_FULL_NAME, 0);
            (0, 0)
        })?;
    }
    sent.map_err(Stop::Dos)
}

/// Frees `nr_FullName` if [`add_notify`] made it.
fn forget_full_name<C: Cpu>(ctx: &mut HandlerContext<'_, C>, request: u32) {
    let full = ctx.mem.read_u32(request + NR_FULL_NAME);
    if ctx.dos.handlers.full_names.remove(&full) {
        let _ = ctx.heap.free(full);
        ctx.mem.write_u32(request + NR_FULL_NAME, 0);
    }
}

/// `EndNotify` (`D1` = `struct NotifyRequest *`), which has no result. Messages
/// of this request that nobody has taken from the port go back to the handler.
fn end_notify_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let what = "EndNotify";
    let request = ctx.cpu.data_register(DataRegister(1));
    let handled = request != 0
        && call(ctx, DOSTRUE, |ctx| {
            let (port, _) = once(ctx, |ctx| {
                let port = ctx.mem.read_u32(request + NR_HANDLER);
                let guest = !crate::dospkt::is_host_port(ctx.dos, port)
                    && crate::dosguest::is_guest_port(ctx.mem, port);
                (if guest { port } else { 0 }, 0)
            })?;
            if port == 0 {
                return Err(Stop::Host);
            }
            let args = [request, 0, 0, 0, 0, 0, 0];
            let sent = caught(packet(ctx, what, port, ACTION_REMOVE_NOTIFY, args, &[]))?;
            reply_messages(ctx, request);
            forget_full_name(ctx, request);
            let error = sent.map_or_else(|code| code, |(_, error)| error as i32);
            Ok((DOSTRUE, Some(error)))
        })?;
    if !handled {
        if request != 0 && ctx.dos.notify.is_started(request) {
            ctx.dos.set_io_err(0);
            reply_messages(ctx, request);
            // After that, as a reply can make the next message.
            ctx.dos.notify.end(request);
            for told in ctx.dos.notify.messages.values_mut() {
                if *told == request {
                    *told = 0;
                }
            }
            forget_full_name(ctx, request);
        }
        ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
    }
    Ok(())
}

/// Replies to the messages about `request` that are still at its port.
fn reply_messages<C: Cpu>(ctx: &mut HandlerContext<'_, C>, request: u32) {
    let port = ctx.mem.read_u32(request + NR_PORT);
    if ctx.mem.read_u32(request + NR_FLAGS) & NRF_SEND_MESSAGE == 0
        || !crate::dosguest::is_guest_port(ctx.mem, port)
    {
        return;
    }
    let mut node = ctx.mem.read_u32(port + MP_MSGLIST);
    while ctx.mem.is_mapped(node, NM_SIZE) {
        let next = ctx.mem.read_u32(node);
        if next == 0 {
            break;
        }
        if ctx.mem.read_u32(node + NM_CLASS) == NOTIFY_CLASS
            && ctx.mem.read_u16(node + NM_CODE) == NOTIFY_CODE
            && ctx.mem.read_u32(node + NM_NREQ) == request
        {
            remove_impl(ctx.mem, node);
            // Which counts for a message of the runtime's own.
            let own = ctx.dos.notify.messages.contains_key(&node);
            reply_msg(ctx, node);
            if own {
                node = next;
                continue;
            }
            let left = ctx.mem.read_u32(request + NR_MSG_COUNT).saturating_sub(1);
            ctx.mem.write_u32(request + NR_MSG_COUNT, left);
        }
        node = next;
    }
}

/// Registers `StartNotify`/`EndNotify` onto [`DOS_LIBRARY_BASE`].
/// Called from [`crate::dispatch::Runtime::new`] alongside the other
/// `dos.library` registrations.
pub fn register_dosnotify_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    DOS_LIBRARY_BASE,
                    DOS_LVOS,
                    "dos.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in DOS_LVOS: {e}", $name));
        };
    }
    reg!("StartNotify", start_notify_handler::<C>);
    reg!("EndNotify", end_notify_handler::<C>);
}

#[cfg(test)]
mod tests {
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::memory::{AddressSpace, FlatMemory};

    use super::*;

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }
    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }
    const RTS: u16 = 0x4E75;

    fn push_move_imm_to_d(words: &mut Vec<u16>, dn: u16, imm: u32) {
        words.push(move_imm_to_d(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
    }
    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }
    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    /// Runs `words` as the whole program (via real A-line trap
    /// dispatch) and returns the final `D0` -- the program's own
    /// "exit code".
    fn run_and_get_d0(words: Vec<u16>) -> u32 {
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + (words.len() as u32) * 2,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed") as u32
    }

    #[test]
    fn start_notify_fails_cleanly_with_action_not_known() {
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, 0); // D1 = NotifyRequest * (unused)
        push_jsr(&mut words, 6, -888); // StartNotify(a6)
        push_jsr(&mut words, 6, -132); // IoErr(a6): D0 = the code StartNotify set
        words.push(RTS);

        // The program's final D0 (its "exit code") is IoErr()'s
        // result, which is only non-zero if StartNotify actually set
        // it -- a stray DOSTRUE-but-no-IoErr bug would read back as 0
        // here, not ERROR_ACTION_NOT_KNOWN.
        assert_eq!(run_and_get_d0(words), ERROR_ACTION_NOT_KNOWN as u32);
    }

    #[test]
    fn a_place_is_told_of_with_the_directory_it_is_in() {
        let place = Place::on_image("DH0:Dir/sub//File/");
        assert_eq!(place.key, "dh0:dir/file");
        assert_eq!(place.parent(), Some("dh0:dir"));
        assert_eq!(Place::on_image("DH0:File").parent(), Some("dh0:"));
        assert_eq!(Place::on_image("DH0:").key, "dh0:");
        assert_eq!(Place::on_image("DH0:").parent(), None);
        assert_eq!(
            Place::on_host(Path::new("/a/B"), false).parent(),
            Some("/a")
        );
    }

    #[test]
    fn a_name_need_not_exist() {
        let top = std::env::temp_dir().join(format!("volamos-notify-none-{}", std::process::id()));
        std::fs::create_dir_all(top.join("real/sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(top.join("real"), top.join("link")).unwrap();
        let vfs = |cwd: &str| {
            let config = crate::vfs::VfsConfig {
                volumes: vec![("DH0".to_string(), top.clone())],
                cwd: cwd.to_string(),
                ..Default::default()
            };
            DosState::new(Some(crate::vfs::Vfs::new(config).unwrap()))
        };
        let dos = vfs("DH0:");
        for (name, path) in [
            ("nodir/x", "nodir/x"),
            ("nodir/x/", "nodir/x"),
            ("nodir/sub/x", "nodir/sub/x"),
            ("nodir/sub//x", "nodir/x"),
            ("nodir/a/b///x", "nodir/x"),
            ("nodir/sub//", "nodir"),
            ("real/none//x", "real/x"),
        ] {
            assert_eq!(
                dos.place_of(name, false),
                Some(Place::on_host(&top.join(path), false)),
                "{name}"
            );
        }
        // The parent of the current directory is where a link to it leads.
        #[cfg(unix)]
        assert_eq!(
            vfs("DH0:link/sub").place_of("/", false),
            Some(Place::on_host(&top.join("real"), false))
        );
        std::fs::remove_dir_all(top).unwrap();
    }

    #[test]
    fn the_hosts_root_is_a_parent() {
        let root = Place::on_host(Path::new("/"), false);
        assert_eq!(root.parent(), None);
        assert_eq!(
            Place::on_host(Path::new("/no-such"), false).parent(),
            Some(root.key.as_str())
        );
    }

    #[test]
    fn a_program_that_has_ended_is_told_of_nothing() {
        let parent = DosState::new(None);
        let mut child = DosState::new(None);
        child.notify.join(&parent.notify.shared());
        let file = Place::on_image("DH0:file");
        parent.notify.start(8, file.clone(), false);
        child.notify.start(8, file.clone(), false);
        child.changed(&Some(file), Links::Ignored);
        assert!(child.notify.pending() && parent.notify.pending());
        drop(child);
        assert_eq!(parent.notify.watches.borrow().list.len(), 1);
        assert_eq!(parent.notify.take_pending(), [8]);
    }

    /// `A:` is `one` and `two`: a new file goes in `one`, though `two` has one
    /// of that name.
    #[test]
    fn a_new_file_on_an_assign_is_told_of_where_it_is() {
        let top = std::env::temp_dir().join(format!("volamos-notify-dirs-{}", std::process::id()));
        for dir in ["one", "two"] {
            std::fs::create_dir_all(top.join(dir)).unwrap();
        }
        std::fs::write(top.join("two/x"), "").unwrap();
        let vfs = crate::vfs::Vfs::new(crate::vfs::VfsConfig {
            volumes: vec![("DH0".to_string(), top.clone())],
            assigns: vec![(
                "A".to_string(),
                vec!["DH0:one".to_string(), "DH0:two".to_string()],
            )],
            cwd: "DH0:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let mut dos = DosState::new(Some(vfs));
        for (request, dir) in [(8, "DH0:one"), (16, "DH0:two")] {
            let place = dos.place_of(dir, false).unwrap();
            dos.notify.start(request, place, false);
        }
        let mut mem = FlatMemory::new(0x1_0000);
        let mut heap = crate::guestmem::GuestHeap::new(0x1000, 0x8000);
        let file = dos
            .open(&mut heap, &mut mem, "A:x", crate::dosfile::MODE_READWRITE)
            .unwrap();
        dos.close(&mut heap, crate::guestmem::addr_from_bptr(file));
        assert_eq!(dos.notify.take_pending(), [8]);
        std::fs::remove_dir_all(top).unwrap();
    }

    /// The file is written without `Open` and `Close`.
    #[test]
    fn a_global_variable_tells_who_watches_env() {
        let env = std::env::temp_dir().join(format!("volamos-notify-env-{}", std::process::id()));
        std::fs::create_dir_all(&env).unwrap();
        let vfs = crate::vfs::Vfs::new(crate::vfs::VfsConfig {
            volumes: vec![("ENV".to_string(), env.clone())],
            cwd: "ENV:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let mut dos = DosState::new(Some(vfs));
        let place = dos.place_of("ENV:", false).unwrap();
        dos.notify.start(8, place, false);
        let mut mem = FlatMemory::new(0x1000);
        write_c_string(&mut mem, 0x100, b"var");
        write_c_string(&mut mem, 0x200, b"text");
        const GVF_GLOBAL_ONLY: u32 = 0x100;
        let mut set = |buffer| {
            crate::dosvar::set_var(&mem, &mut dos, 0x100, buffer, -1, GVF_GLOBAL_ONLY).unwrap();
            dos.notify.take_pending()
        };
        assert_eq!(set(0x200), [8], "set");
        assert_eq!(set(0), [8], "deleted");
        assert_eq!(set(0), [0; 0], "there was none");
        std::fs::remove_dir_all(env).unwrap();
    }

    #[test]
    fn end_notify_always_succeeds() {
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, 0); // D1 = NotifyRequest * (unused)
        push_jsr(&mut words, 6, -894); // EndNotify(a6)
        words.push(RTS);

        assert_eq!(run_and_get_d0(words), DOSTRUE);
    }
}
