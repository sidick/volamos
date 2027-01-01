//! Whole files for [`crate::icon`] on any volume (issue #792): read, written or
//! deleted by name, and what kind of object a name is.
//!
//! On the volume of a handler process that takes several packets, so these are made
//! of steps ([`crate::dossteps`]) and belong in a [`crate::dossteps::run`]. Where a
//! name is on one of the runtime's own volumes, host directories and disk images,
//! what is there is done at once.
//!
//! The packets are those `icon.library` 40.1 sends on a real Kickstart 3.1
//! (`fixtures/iconcalls`), but for two things:
//!
//! - After it wrote or deleted an icon the real one locks it and the directory it
//!   is in, for `UpdateWorkbench()`. There is no Workbench here to tell.
//! - An icon that can't be written is an error here. The real one writes through a
//!   buffer, doesn't look at what became of it when it closes the file, and says it
//!   worked.

use crate::cpu::Cpu;
use crate::dispatch::HandlerContext;
use crate::dosfile::{ERROR_DISK_FULL, ERROR_OBJECT_WRONG_TYPE, MODE_NEWFILE, MODE_OLDFILE};
use crate::dosfilepkt::{
    ACTION_DELETE_OBJECT, ACTION_END, ACTION_LOCATE_OBJECT, ACTION_PARENT, ACTION_SET_PROTECT,
    ACTION_WRITE, FH_ARG1, OpenedFile, examine_into, forget_handle, free_lock, lock_port,
    open_file,
};
use crate::doslock::{FIB_SIZE, SHARED_LOCK};
use crate::dosprogpkt::read_all;
use crate::dosprotect::FIBF_EXECUTE;
use crate::dossteps::{
    Done, Flow, Search, Stop, alloc, caught, following, free, once, packet, release, step,
};
use crate::guestmem::{addr_from_bptr, guest_name};
use crate::memory::AddressSpace;

/// `fib_Protection`.
const FIB_PROTECTION: u32 = 116;

/// What a new icon's protection bits are set to: it can't be executed.
const ICON_PROTECTION: u32 = FIBF_EXECUTE;

/// What a call came to: that of a handler, or the name it has on one of the
/// runtime's own volumes.
fn handled<T>(name: &[u8], flow: Flow<T>) -> Flow<Result<T, String>> {
    match flow {
        Ok(value) => Ok(Ok(value)),
        Err(Stop::Host) => Ok(Err(guest_name(name))),
        // By way of a soft link or an assign.
        Err(Stop::Elsewhere(name)) => Ok(Err(guest_name(&name))),
        Err(stop) => Err(stop),
    }
}

/// `dp_Res1`, or `dp_Res2` as the error if that is 0.
fn succeeded((res1, res2): (u32, u32)) -> Flow<u32> {
    if res1 == 0 {
        return Err(Stop::Dos(res2 as i32));
    }
    Ok(res1)
}

/// Closes a file; whether that worked. A handler may have nothing to say to that, and
/// answer 0 without an error.
fn close<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, file: &OpenedFile) -> Flow<()> {
    let id = file_id(ctx, file)?;
    let end = [id, 0, 0, 0, 0, 0, 0];
    let ended = caught(packet(ctx, what, file.target.port, ACTION_END, end, &[]))?;
    once(ctx, |ctx| {
        forget_handle(ctx, file.handle);
        (0, 0)
    })?;
    match ended.map_err(Stop::Dos)? {
        (0, error) if error != 0 => Err(Stop::Dos(error as i32)),
        _ => Ok(()),
    }
}

/// What the handler calls the file.
fn file_id<C: Cpu>(ctx: &mut HandlerContext<'_, C>, file: &OpenedFile) -> Flow<u32> {
    once(ctx, |ctx| (ctx.mem.read_u32(file.handle + FH_ARG1), 0)).map(|(id, _)| id)
}

/// The whole of the file `name`; one larger than `limit` is
/// `ERROR_OBJECT_WRONG_TYPE`.
pub(crate) fn read_file<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &[u8],
    limit: usize,
) -> Flow<Vec<u8>> {
    let opened = open_file(ctx, what, name, None, MODE_OLDFILE as u32);
    let file = match handled(name, opened)? {
        Ok(file) => file,
        Err(name) => {
            return step(ctx, |ctx| {
                let bytes = ctx.dos.read_whole_file(&name, limit).map_err(Stop::Dos)?;
                Ok(Done::Object(bytes, 0))
            })
            .map(|done| done.object().0);
        }
    };
    let id = file_id(ctx, &file)?;
    let read = caught(read_all(ctx, what, file.target.port, id, Some(limit)))?;
    let task = ctx.current_task;
    let bytes = caught(step(ctx, |ctx| {
        let bytes = ctx.dos.handlers.loads.remove(&task).unwrap_or_default();
        read.map_err(Stop::Dos)?;
        Ok(Done::Object(bytes, 0))
    }))?;
    // It has been read, whatever becomes of this.
    let _ = caught(close(ctx, what, &file))?;
    release(ctx, what, file.target)?;
    Ok(bytes.map_err(Stop::Dos)?.object().0)
}

/// Makes the icon file `name`, or replaces it. `make_dir` is for a host directory
/// only: see [`crate::dosfile::DosState::write_icon_file`].
pub(crate) fn write_icon<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &[u8],
    bytes: &[u8],
    make_dir: bool,
) -> Flow<()> {
    let opened = open_file(ctx, what, name, None, MODE_NEWFILE as u32);
    let file = match handled(name, opened)? {
        Ok(file) => file,
        Err(name) => {
            let written = ctx.dos.write_icon_file(&name, bytes, make_dir);
            return written.map_err(Stop::Dos);
        }
    };
    let written = caught(write_all(ctx, what, &file, bytes))?;
    let closed = caught(close(ctx, what, &file))?;
    let port = file.target.port;
    let result = written.and(closed);
    if result.is_ok() {
        let args = [0, file.target.lock, 0, ICON_PROTECTION, 0, 0, 0];
        let names = [(2, &file.path[..])];
        // Not every filesystem has them.
        let _ = caught(packet(ctx, what, port, ACTION_SET_PROTECT, args, &names))?;
    }
    release(ctx, what, file.target)?;
    result.map_err(Stop::Dos)
}

fn write_all<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    file: &OpenedFile,
    bytes: &[u8],
) -> Flow<()> {
    let id = file_id(ctx, file)?;
    // As it is now, should another task change it while this one waits.
    let len = bytes.len() as u32;
    let buffer = alloc(ctx, len)?;
    let (len, _) = once(ctx, |ctx| {
        for (i, &byte) in bytes.iter().enumerate() {
            ctx.mem.write_u8(buffer + i as u32, byte);
        }
        (len, 0)
    })?;
    let args = [id, buffer, len, 0, 0, 0, 0];
    let written = caught(packet(ctx, what, file.target.port, ACTION_WRITE, args, &[]))?;
    free(ctx, buffer)?;
    match written.map_err(Stop::Dos)? {
        (written, _) if written == len => Ok(()),
        (written, error) if (written as i32) < 0 && error != 0 => Err(Stop::Dos(error as i32)),
        _ => Err(Stop::Dos(ERROR_DISK_FULL)),
    }
}

/// `DeleteFile(name)`.
pub(crate) fn delete_file<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &[u8],
) -> Flow<()> {
    let deleted = following(
        ctx,
        what,
        name,
        None,
        Search::Object,
        |ctx, target, name| {
            let args = [target.lock, 0, 0, 0, 0, 0, 0];
            let names = [(1, name)];
            packet(ctx, what, target.port, ACTION_DELETE_OBJECT, args, &names)
        },
    );
    match handled(name, deleted)? {
        Ok((answer, target)) => {
            release(ctx, what, target)?;
            succeeded(answer).map(|_| ())
        }
        Err(name) => ctx.dos.delete_file(&name).map_err(Stop::Dos),
    }
}

/// What an object is, for its default icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The root of a volume.
    Volume,
    Directory,
    /// With its protection bits.
    File(u32),
}

/// What `name` is, and a lock on it (a BPTR) that is the caller's to free. The real
/// library asks a directory for its parent to tell a volume.
pub(crate) fn kind_of<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    name: &[u8],
) -> Flow<(Kind, u32)> {
    let located = following(
        ctx,
        what,
        name,
        None,
        Search::Object,
        |ctx, target, name| {
            let args = [target.lock, 0, SHARED_LOCK as u32, 0, 0, 0, 0];
            let names = [(1, name)];
            packet(ctx, what, target.port, ACTION_LOCATE_OBJECT, args, &names)
        },
    );
    let lock = match handled(name, located)? {
        Ok((answer, target)) => {
            release(ctx, what, target)?;
            succeeded(answer)?
        }
        Err(name) => {
            let locked = step(ctx, |ctx| {
                let lock = ctx.dos.lock(ctx.heap, ctx.mem, &name, SHARED_LOCK);
                Ok(Done::Pair(lock.map_err(Stop::Dos)?, 0))
            })?;
            locked.pair().0
        }
    };
    let kind = caught(kind_of_lock(ctx, what, lock))?;
    if kind.is_err() {
        free_lock(ctx, what, lock)?;
    }
    Ok((kind.map_err(Stop::Dos)?, lock))
}

fn kind_of_lock<C: Cpu>(ctx: &mut HandlerContext<'_, C>, what: &str, lock: u32) -> Flow<Kind> {
    let fib = alloc(ctx, FIB_SIZE)?;
    let examined = caught(examine_into(ctx, what, lock, fib, false, |_, _| true))?;
    let (protection, _) = once(ctx, |ctx| (ctx.mem.read_u32(fib + FIB_PROTECTION), 0))?;
    free(ctx, fib)?;
    let (_, entry_type) = examined.map_err(Stop::Dos)?;
    if entry_type < 0 {
        return Ok(Kind::File(protection));
    }
    // 0 for the runtime's own.
    let (port, _) = once(ctx, |ctx| {
        (lock_port(ctx.dos, ctx.mem, lock).unwrap_or(0), 0)
    })?;
    let parent = if port != 0 {
        packet(
            ctx,
            what,
            port,
            ACTION_PARENT,
            [lock, 0, 0, 0, 0, 0, 0],
            &[],
        )
    } else {
        step(ctx, |ctx| {
            let parent = ctx.dos.parent_dir(ctx.heap, ctx.mem, addr_from_bptr(lock));
            Ok(Done::Pair(parent.unwrap_or(0), 0))
        })
        .map(Done::pair)
    };
    let (parent, _) = parent?;
    // Also if somebody has the parent locked for themselves: the real library gives
    // such a directory the icon of a disk too.
    if parent == 0 {
        return Ok(Kind::Volume);
    }
    free_lock(ctx, what, parent)?;
    Ok(Kind::Directory)
}

impl crate::dosfile::DosState {
    /// The whole of a file on one of the runtime's own volumes.
    fn read_whole_file(&mut self, name: &str, limit: usize) -> Result<Vec<u8>, i32> {
        use crate::dosfile::{map_io_error, map_vfs_error};
        if let Some(read) = self.dev_read_file(name) {
            return read.and_then(|bytes| match bytes.len() <= limit {
                true => Ok(bytes),
                false => Err(ERROR_OBJECT_WRONG_TYPE),
            });
        }
        let vfs = self.vfs.as_ref();
        let host = vfs
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?
            .resolve(name, crate::vfs::ResolveMode::MustExist)
            .map_err(|e| map_vfs_error(&e))?;
        let meta = std::fs::metadata(&host).map_err(|e| map_io_error(&e))?;
        if !meta.is_file() || meta.len() > limit as u64 {
            return Err(ERROR_OBJECT_WRONG_TYPE);
        }
        std::fs::read(host).map_err(|e| map_io_error(&e))
    }

    /// Writes an icon file on one of the runtime's own volumes. In a host directory
    /// it is replaced in one go, and keeps the protection bits it has: setting them
    /// would mean a `.uaem` file for each icon. With `make_dir` the directory it
    /// goes in is made there if it is missing (for `ENV:Sys`).
    fn write_icon_file(&mut self, name: &str, bytes: &[u8], make_dir: bool) -> Result<(), i32> {
        match self.dev_write_file(name, bytes) {
            Some(written) => {
                written?;
                let _ = self.dev_set_protection(name, ICON_PROTECTION);
            }
            None => {
                self.replace_host_file(name, bytes, make_dir)?;
                self.changed_name(name);
            }
        }
        Ok(())
    }

    fn replace_host_file(&self, name: &str, bytes: &[u8], make_dir: bool) -> Result<(), i32> {
        use crate::dosfile::{map_io_error, map_vfs_error};
        use crate::vfs::ResolveMode::ParentMustExist;
        let vfs = self.vfs.as_ref();
        let vfs = vfs.ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        if make_dir && let Some((dir, _)) = name.rsplit_once('/') {
            let dir = vfs
                .resolve(dir, ParentMustExist)
                .map_err(|e| map_vfs_error(&e))?;
            if !dir.exists() {
                vfs.check_writable(&dir).map_err(|e| map_vfs_error(&e))?;
                std::fs::create_dir(&dir).map_err(|e| map_io_error(&e))?;
                self.changed_host(&dir, crate::dosnotify::Links::Ignored);
            }
        }
        let host = vfs
            .resolve(name, ParentMustExist)
            .map_err(|e| map_vfs_error(&e))?;
        vfs.check_writable(&host).map_err(|e| map_vfs_error(&e))?;
        // Write beside the target and rename over it, so a failed or
        // interrupted write leaves the old icon intact rather than truncated.
        // A symlinked target is written through, not replaced by a file; the
        // temp name is short and fixed so a long legal name cannot overflow
        // the host's limit with a suffix.
        let host = std::fs::canonicalize(&host).unwrap_or(host);
        let tmp = host.with_file_name(".volamos-icon-tmp");
        std::fs::write(&tmp, bytes)
            .and_then(|()| std::fs::rename(&tmp, &host))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                map_io_error(&e)
            })
    }
}
