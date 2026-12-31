//! `dos.library` record locks: `LockRecord`, `LockRecords`, `UnLockRecord` and
//! `UnLockRecords`, which lock a range of bytes of an open file.
//!
//! They only hold off other record locks, not `Read` or `Write`. What they do
//! was measured on Kickstart 3.1 and 3.2 on FFS (`fixtures/doscalls`):
//!
//! - A lock belongs to the file handle. Two that overlap collide if they are
//!   from different handles on the same file and one of them is exclusive. A
//!   handle can lock the same range twice, and then unlocks it twice.
//! - A collision fails with [`ERROR_LOCK_COLLISION`] at once for the `_IMMED`
//!   modes and for a timeout of 0, and otherwise with [`ERROR_LOCK_TIMEOUT`]
//!   when the timeout, in ticks, is over.
//! - Unlocking needs the same handle, offset and length, or it fails with
//!   [`ERROR_RECORD_NOT_LOCKED`].
//! - `LockRecords` locks all or none.
//!
//! One thing differs: there a lock stays when its handle is closed without
//! unlocking it, until nothing has the file open any more, and a new handle can
//! come to own it. Here it goes with the handle.
//!
//! The locks are kept in [`DosState::record_locks`], for files on a host
//! directory and on a disk image alike. A handler's files aren't covered.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{DosState, HostHandle};
use crate::guestmem::addr_from_bptr;
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;
use std::time::Duration;

/// `ERROR_RECORD_NOT_LOCKED`, `<dos/dos.h>`.
pub const ERROR_RECORD_NOT_LOCKED: i32 = 240;
/// `ERROR_LOCK_COLLISION`, `<dos/dos.h>`.
pub const ERROR_LOCK_COLLISION: i32 = 241;
/// `ERROR_LOCK_TIMEOUT`, `<dos/dos.h>`.
pub const ERROR_LOCK_TIMEOUT: i32 = 242;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// The modes of `<dos/record.h>`: `REC_EXCLUSIVE` 0, `REC_EXCLUSIVE_IMMED` 1,
/// `REC_SHARED` 2 and `REC_SHARED_IMMED` 3.
const REC_IMMED_BIT: u32 = 1;
const REC_SHARED_BIT: u32 = 2;

/// `struct RecordLock`: `rec_FH`, `rec_Offset`, `rec_Length`, `rec_Mode`.
const RECORD_LOCK_SIZE: u32 = 16;

/// How often a call that waits looks again.
const RETRY: Duration = Duration::from_millis(20);

/// One locked range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordLock {
    /// The address of the `FileHandle` it belongs to.
    owner: u32,
    offset: u32,
    length: u32,
    exclusive: bool,
    /// Don't wait for it. Not part of a lock that is held.
    immediate: bool,
}

impl RecordLock {
    fn new(owner: u32, offset: u32, length: u32, mode: u32) -> Self {
        Self {
            owner,
            offset,
            length,
            exclusive: mode & REC_SHARED_BIT == 0,
            immediate: mode & REC_IMMED_BIT != 0,
        }
    }

    fn overlaps(&self, other: &Self) -> bool {
        let end = |lock: &Self| u64::from(lock.offset) + u64::from(lock.length);
        u64::from(self.offset) < end(other) && u64::from(other.offset) < end(self)
    }
}

impl DosState {
    /// Whether the handles at `a` and `b` are open on the same file.
    fn same_file(&self, a: u32, b: u32) -> bool {
        match (self.handles.get(&a), self.handles.get(&b)) {
            (
                Some(HostHandle::HostFile { host_path: a, .. }),
                Some(HostHandle::HostFile { host_path: b, .. }),
            ) => crate::doslock::same_object(a, b),
            _ => self.dev_same_file(a, b),
        }
    }

    /// The first of `wanted` that another handle's lock is in the way of.
    fn collision<'a>(&self, wanted: &'a [RecordLock]) -> Option<&'a RecordLock> {
        wanted.iter().find(|new| {
            self.record_locks.iter().any(|held| {
                held.owner != new.owner
                    && (held.exclusive || new.exclusive)
                    && held.overlaps(new)
                    && self.same_file(held.owner, new.owner)
            })
        })
    }

    /// Forgets the locks of the handle at `addr`, which is being closed.
    pub(crate) fn forget_records(&mut self, addr: u32) {
        self.record_locks.retain(|lock| lock.owner != addr);
    }

    fn unlock_record(&mut self, owner: u32, offset: u32, length: u32) -> Result<(), i32> {
        let at = self
            .record_locks
            .iter()
            .position(|held| (held.owner, held.offset, held.length) == (owner, offset, length))
            .ok_or(ERROR_RECORD_NOT_LOCKED)?;
        self.record_locks.remove(at);
        Ok(())
    }
}

fn finish<C: Cpu>(ctx: &mut HandlerContext<'_, C>, done: Result<(), i32>) {
    ctx.dos.set_io_err(done.err().unwrap_or(0));
    let result = if done.is_ok() { DOSTRUE } else { DOSFALSE };
    ctx.cpu.set_data_register(DataRegister(0), result);
}

/// Locks all of `wanted`, waiting up to `ticks` for it. The call is made again
/// from its start if the task is switched away from meanwhile.
fn lock_all<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>, wanted: &[RecordLock], ticks: u32) {
    let task = ctx.current_task;
    let end = |ctx: &mut HandlerContext<'_, C>, done| {
        if ctx.dos.record_waits.remove(&task).is_some() {
            // Or the task's next `Delay` takes over this one's deadline.
            ctx.timers.remove_delay(task);
        }
        finish(ctx, done);
    };
    if let Some(error) = wanted
        .iter()
        .find_map(|lock| ctx.dos.not_a_file(lock.owner))
    {
        return end(ctx, Err(error));
    }
    loop {
        let Some(blocked) = ctx.dos.collision(wanted) else {
            ctx.dos.record_locks.extend_from_slice(wanted);
            return end(ctx, Ok(()));
        };
        if blocked.immediate || ticks == 0 {
            return end(ctx, Err(ERROR_LOCK_COLLISION));
        }
        let now = ctx.timers.now();
        let timeout = Duration::from_millis(u64::from(ticks) * 1000 / 50);
        let deadline = *ctx.dos.record_waits.entry(task).or_insert(now + timeout);
        if now >= deadline {
            return end(ctx, Err(ERROR_LOCK_TIMEOUT));
        }
        if crate::dosdate::block_current_for(ctx, RETRY.min(deadline - now)) {
            return;
        }
    }
}

/// `LockRecord` (`D1` = file, `D2` = offset, `D3` = length, `D4` = mode, `D5` =
/// timeout in ticks). `D0` = `DOSTRUE`/`DOSFALSE`, with `IoErr()` set.
fn lock_record_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let reg = |n| ctx.cpu.data_register(DataRegister(n));
    let wanted = RecordLock::new(addr_from_bptr(reg(1)), reg(2), reg(3), reg(4));
    let ticks = reg(5);
    lock_all(ctx, &[wanted], ticks);
    Ok(())
}

/// The records of the array at `addr`, which ends with one without a file.
fn record_array<C: Cpu>(ctx: &HandlerContext<'_, C>, mut addr: u32) -> Vec<RecordLock> {
    let mut records = Vec::new();
    while addr != 0 && ctx.mem.is_mapped(addr, RECORD_LOCK_SIZE) {
        let field = |n: u32| ctx.mem.read_u32(addr + n * 4);
        if field(0) == 0 {
            break;
        }
        let owner = ctx
            .dos
            .resolve_copied_handle(&*ctx.mem, addr_from_bptr(field(0)));
        records.push(RecordLock::new(owner, field(1), field(2), field(3)));
        addr += RECORD_LOCK_SIZE;
    }
    records
}

/// `LockRecords` (`D1` = array of `struct RecordLock`, `D2` = timeout in
/// ticks). `D0` = `DOSTRUE`/`DOSFALSE`, with `IoErr()` set.
fn lock_records_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let wanted = record_array(ctx, ctx.cpu.data_register(DataRegister(1)));
    let ticks = ctx.cpu.data_register(DataRegister(2));
    lock_all(ctx, &wanted, ticks);
    Ok(())
}

/// `UnLockRecord` (`D1` = file, `D2` = offset, `D3` = length). `D0` =
/// `DOSTRUE`/`DOSFALSE`, with `IoErr()` set.
fn unlock_record_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let owner = addr_from_bptr(ctx.cpu.data_register(DataRegister(1)));
    let offset = ctx.cpu.data_register(DataRegister(2));
    let length = ctx.cpu.data_register(DataRegister(3));
    let done = match ctx.dos.not_a_file(owner) {
        Some(error) => Err(error),
        None => ctx.dos.unlock_record(owner, offset, length),
    };
    finish(ctx, done);
    Ok(())
}

/// `UnLockRecords` (`D1` = array of `struct RecordLock`). `D0` = `DOSFALSE` with
/// `IoErr()` set if one of them wasn't locked; the others are unlocked.
fn unlock_records_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let mut done = Ok(());
    for lock in record_array(ctx, ctx.cpu.data_register(DataRegister(1))) {
        done = done.and(ctx.dos.unlock_record(lock.owner, lock.offset, lock.length));
    }
    finish(ctx, done);
    Ok(())
}

/// Registers the four calls. Called from [`crate::dispatch::Runtime::new`].
pub fn register_dosrecord_handlers<C: Cpu + 'static>(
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
    reg!("LockRecord", lock_record_handler::<C>);
    reg!("LockRecords", lock_records_handler::<C>);
    reg!("UnLockRecord", unlock_record_handler::<C>);
    reg!("UnLockRecords", unlock_records_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_overlap_only_where_they_share_a_byte() {
        let lock = |offset, length| RecordLock::new(1, offset, length, 0);
        assert!(lock(0, 4).overlaps(&lock(3, 4)));
        assert!(lock(3, 4).overlaps(&lock(0, 4)));
        assert!(!lock(0, 4).overlaps(&lock(4, 4)));
        assert!(!lock(4, 0).overlaps(&lock(4, 4)), "no bytes at all");
        assert!(
            lock(u32::MAX, 9).overlaps(&lock(u32::MAX, 1)),
            "no wrapping"
        );
    }

    #[test]
    fn unlocking_needs_the_same_owner_and_range() {
        let mut dos = DosState::new(None);
        dos.record_locks.push(RecordLock::new(8, 0, 4, 0));
        for (owner, offset, length) in [(9, 0, 4), (8, 1, 4), (8, 0, 3)] {
            assert_eq!(
                dos.unlock_record(owner, offset, length),
                Err(ERROR_RECORD_NOT_LOCKED)
            );
        }
        assert_eq!(dos.unlock_record(8, 0, 4), Ok(()));
        assert_eq!(
            dos.unlock_record(8, 0, 4),
            Err(ERROR_RECORD_NOT_LOCKED),
            "it was locked once"
        );
    }

    #[test]
    fn closing_a_handle_drops_its_locks_only() {
        let mut dos = DosState::new(None);
        dos.record_locks.push(RecordLock::new(8, 0, 4, 0));
        dos.record_locks.push(RecordLock::new(9, 0, 4, 2));
        dos.forget_records(8);
        assert_eq!(dos.record_locks, [RecordLock::new(9, 0, 4, 2)]);
    }
}
