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
//! - `LockRecords` locks one after the other, each with the whole timeout, and
//!   unlocks those it has if one fails. `UnLockRecords` goes on after one that
//!   fails.
//!
//! One thing differs: there a lock stays when its handle is closed without
//! unlocking it, until nothing has the file open any more, and a new handle can
//! come to own it. Here it goes with the handle.
//!
//! The locks are kept in [`DosState::record_locks`], for files on a host
//! directory and on a disk image alike. A handler's files are its own business:
//! it is sent `ACTION_LOCK_RECORD` and `ACTION_FREE_RECORD` for each record, by
//! the calls on an array too, which may have files of both kinds (measured with
//! `fixtures/dircalls notify`). `NIL:` has no handler, so a record of it can't be
//! locked, and `IoErr()` is left alone.
//!
//! A program can send the two packets itself ([`crate::dospkt`]). `DoPkt` waits
//! as `LockRecord` does; a packet sent with `PutMsg` or `SendPkt` waits in
//! [`DosState::record_packets`] and the program goes on, as it may be the one to
//! unlock the record (measured with `fixtures/recordpackets`).

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{DosState, HostHandle};
use crate::dosfilepkt::FH_ARG1;
use crate::dossteps::{Done as Step, Flow, Stop, call, caught, once, packet, step};
use crate::guestmem::addr_from_bptr;
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;
use crate::taskswitch::TaskScheduler;
use std::time::Duration;

/// `ERROR_RECORD_NOT_LOCKED`, `<dos/dos.h>`.
pub const ERROR_RECORD_NOT_LOCKED: i32 = 240;
/// `ERROR_LOCK_COLLISION`, `<dos/dos.h>`.
pub const ERROR_LOCK_COLLISION: i32 = 241;
/// `ERROR_LOCK_TIMEOUT`, `<dos/dos.h>`.
pub const ERROR_LOCK_TIMEOUT: i32 = 242;

/// Packet types (`<dos/dosextens.h>`).
pub(crate) const ACTION_LOCK_RECORD: u32 = 2008;
pub(crate) const ACTION_FREE_RECORD: u32 = 2009;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// The modes of `<dos/record.h>`: `REC_EXCLUSIVE` 0, `REC_EXCLUSIVE_IMMED` 1,
/// `REC_SHARED` 2 and `REC_SHARED_IMMED` 3.
const REC_IMMED_BIT: u32 = 1;
const REC_SHARED_BIT: u32 = 2;

/// `struct RecordLock`: `rec_FH`, `rec_Offset`, `rec_Length`, `rec_Mode`.
const RECORD_LOCK_SIZE: u32 = 16;

/// Its fields, with the address of the `FileHandle` first.
type Record = [u32; 4];

/// How often a call that waits looks again.
const RETRY: Duration = Duration::from_millis(20);

/// A timeout, which is in fiftieths of a second.
fn ticks_to_time(ticks: u32) -> Duration {
    Duration::from_millis(u64::from(ticks) * 1000 / 50)
}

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

    /// Whether another handle's lock is in the way of `wanted`.
    fn collides(&self, wanted: &RecordLock) -> bool {
        self.record_locks.iter().any(|held| {
            held.owner != wanted.owner
                && (held.exclusive || wanted.exclusive)
                && held.overlaps(wanted)
                && self.same_file(held.owner, wanted.owner)
        })
    }

    /// Forgets the locks of the handle at `addr`, which is being closed. A
    /// packet that waits for one is left to run out of time: the address can be
    /// the next file's.
    pub(crate) fn forget_records(&mut self, addr: u32) {
        self.record_locks.retain(|lock| lock.owner != addr);
        self.record_packets.retain(|(_, lock)| lock.owner != addr);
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

/// What came of locking or unlocking one record: `IoErr()` either way, `None` for
/// a call that leaves it alone since the handle has no handler to ask (`NIL:`).
type Done = Result<i32, Option<i32>>;

/// Locks `wanted`, whose file is not a handler's, waiting up to `ticks` for it.
/// `None` if the task was switched away from meanwhile: the call is made again
/// from its start.
fn lock_here<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    wanted: &RecordLock,
    ticks: u32,
) -> Option<Done> {
    let task = ctx.current_task;
    let done = loop {
        if let Some(error) = no_records(ctx.dos, wanted.owner) {
            break Err(error);
        }
        if !ctx.dos.collides(wanted) {
            ctx.dos.record_locks.push(*wanted);
            break Ok(0);
        }
        if wanted.immediate || ticks == 0 {
            break Err(Some(ERROR_LOCK_COLLISION));
        }
        let now = ctx.timers.now();
        let timeout = ticks_to_time(ticks);
        let deadline = *ctx.dos.record_waits.entry(task).or_insert(now + timeout);
        if now >= deadline {
            break Err(Some(ERROR_LOCK_TIMEOUT));
        }
        if crate::dosdate::block_current_for(ctx, RETRY.min(deadline - now)) {
            return None;
        }
    };
    if ctx.dos.record_waits.remove(&task).is_some() {
        // Or the task's next `Delay` takes over this one's deadline.
        ctx.timers.remove_delay(task);
    }
    Some(done)
}

/// Why the handle at `owner`, which is not a handler's, can have no records;
/// the error is what [`Done`] has.
fn no_records(dos: &DosState, owner: u32) -> Option<Option<i32>> {
    match dos.handles.get(&owner) {
        Some(HostHandle::Null) => Some(None),
        _ => dos.not_a_file(owner).map(Some),
    }
}

/// Sends the handler of the file at `owner` a packet with `args` behind its
/// `fh_Arg1`, as a step ([`crate::dossteps`]); `None` if it has none.
fn ask_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    owner: u32,
    action: u32,
    args: [u32; 4],
) -> Flow<Option<Done>> {
    let (port, file) = once(ctx, |ctx| match crate::dosguest::handler_port(ctx, owner) {
        Some(port) => (port, ctx.mem.read_u32(owner + FH_ARG1)),
        None => (0, 0),
    })?;
    if port == 0 {
        return Ok(None);
    }
    let args = [file, args[0], args[1], args[2], args[3], 0, 0];
    let sent = caught(packet(ctx, what, port, action, args, &[]))?;
    Ok(Some(match sent {
        Ok((0, error)) => Err(Some(error as i32)),
        Ok((_, error)) => Ok(error as i32),
        Err(error) => Err(Some(error)),
    }))
}

/// Does `work`, which is about a file that is not a handler's, as a step.
fn here<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    work: impl FnOnce(&mut HandlerContext<'_, C>) -> Option<Done>,
) -> Flow<Done> {
    let done = caught(step(ctx, |ctx| match work(ctx) {
        None => Err(Stop::Parked),
        Some(Ok(error)) => Ok(Step::Pair(1, error as u32)),
        Some(Err(None)) => Ok(Step::Pair(0, 0)),
        Some(Err(Some(error))) => Err(Stop::Dos(error)),
    }))?;
    Ok(match done.map(Step::pair) {
        Ok((1, error)) => Ok(error as i32),
        Ok(_) => Err(None),
        Err(error) => Err(Some(error)),
    })
}

/// Locks one record.
fn lock_one<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    record: Record,
    ticks: u32,
) -> Flow<Done> {
    let [owner, offset, length, mode] = record;
    let args = [offset, length, mode, ticks];
    if let Some(done) = ask_handler(ctx, what, owner, ACTION_LOCK_RECORD, args)? {
        return Ok(done);
    }
    let wanted = RecordLock::new(owner, offset, length, mode);
    here(ctx, |ctx| lock_here(ctx, &wanted, ticks))
}

/// Unlocks one record.
fn unlock_one<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    [owner, offset, length, _]: Record,
) -> Flow<Done> {
    let args = [offset, length, 0, 0];
    if let Some(done) = ask_handler(ctx, what, owner, ACTION_FREE_RECORD, args)? {
        return Ok(done);
    }
    here(ctx, |ctx| Some(unlock_here(ctx, owner, offset, length)))
}

/// Unlocks a record of the file at `owner`, which is not a handler's.
fn unlock_here<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    owner: u32,
    offset: u32,
    length: u32,
) -> Done {
    if let Some(error) = no_records(ctx.dos, owner) {
        return Err(error);
    }
    ctx.dos.unlock_record(owner, offset, length).map_err(Some)?;
    grant_waiting_packets(ctx);
    Ok(0)
}

/// `ACTION_LOCK_RECORD` or `ACTION_FREE_RECORD` for one of the runtime's own
/// files, with the packet's arguments ([`crate::dospkt`]): `dp_Res1` and
/// `dp_Res2`, or `None` if the task was switched away from and will send the
/// packet again. They do what the calls do (measured on Kickstart 3.1 and 3.2
/// with `fixtures/recordpackets`).
pub(crate) fn record_packet<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    action: u32,
    [owner, offset, length, mode, ticks]: [u32; 5],
) -> Option<(u32, u32)> {
    let done = if action == ACTION_LOCK_RECORD {
        lock_here(ctx, &RecordLock::new(owner, offset, length, mode), ticks)?
    } else {
        unlock_here(ctx, owner, offset, length)
    };
    let (result, error) = answer(done);
    Some((result, error.unwrap_or(0) as u32))
}

/// Keeps the `ACTION_LOCK_RECORD` packet in `msg` until its record is free or
/// its time is up, if it has to wait: whoever sends a packet with `PutMsg` or
/// `SendPkt` goes on meanwhile, and may be the one to free the record. `false`
/// if [`record_packet`] can answer it at once.
pub(crate) fn queue_record_packet<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    msg: u32,
    [owner, offset, length, mode, ticks]: [u32; 5],
) -> bool {
    let wanted = RecordLock::new(owner, offset, length, mode);
    if wanted.immediate
        || ticks == 0
        || no_records(ctx.dos, owner).is_some()
        || !ctx.dos.collides(&wanted)
    {
        return false;
    }
    let deadline = ctx.timers.now() + ticks_to_time(ticks);
    ctx.timers.remove_record_packet(msg);
    ctx.dos.record_packets.retain(|(other, _)| *other != msg);
    // The answer is due even if the sender has ended, but not to a port whose
    // own task has.
    let reply_task = crate::dospkt::reply_task(ctx.mem, msg);
    ctx.timers.add_record_packet(msg, deadline, reply_task);
    ctx.dos.record_packets.push((msg, wanted));
    true
}

/// Answers the waiting packets whose records are free now, the first one first.
pub(crate) fn grant_waiting_packets<C: Cpu>(ctx: &mut HandlerContext<'_, C>) {
    for (msg, wanted) in std::mem::take(&mut ctx.dos.record_packets) {
        if !ctx.timers.has_record_packet(msg) {
            continue;
        }
        if ctx.dos.collides(&wanted) {
            ctx.dos.record_packets.push((msg, wanted));
            continue;
        }
        ctx.dos.record_locks.push(wanted);
        ctx.timers.remove_record_packet(msg);
        crate::dospkt::reply_packet(ctx.mem, ctx.tasks, msg, DOSTRUE, 0);
    }
}

/// The time of the waiting packet in `msg` is up.
pub(crate) fn packet_timed_out<M: AddressSpace>(mem: &mut M, tasks: &mut TaskScheduler, msg: u32) {
    crate::dospkt::reply_packet(mem, tasks, msg, DOSFALSE, ERROR_LOCK_TIMEOUT as u32);
}

/// `D0` and `IoErr()` for the caller.
fn answer(done: Done) -> (u32, Option<i32>) {
    match done {
        Ok(error) => (DOSTRUE, Some(error)),
        Err(error) => (DOSFALSE, error),
    }
}

/// `LockRecord` (`D1` = file, `D2` = offset, `D3` = length, `D4` = mode, `D5` =
/// timeout in ticks). `D0` = `DOSTRUE`/`DOSFALSE`, with `IoErr()` set.
fn lock_record_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let reg = |n| ctx.cpu.data_register(DataRegister(n));
    let record = [addr_from_bptr(reg(1)), reg(2), reg(3), reg(4)];
    let ticks = reg(5);
    call(ctx, DOSFALSE, |ctx| {
        lock_one(ctx, "LockRecord", record, ticks).map(answer)
    })?;
    Ok(())
}

/// The records of the array at `addr`, which ends with one without a file. It is
/// read once: it may change while the call waits.
fn record_array<C: Cpu>(ctx: &mut HandlerContext<'_, C>, mut addr: u32) -> Flow<Vec<Record>> {
    let fields = step(ctx, |ctx| {
        let mut fields = Vec::new();
        while addr != 0 && ctx.mem.is_mapped(addr, RECORD_LOCK_SIZE) {
            let [file, offset, length, mode] = [0, 4, 8, 12].map(|at| ctx.mem.read_u32(addr + at));
            if file == 0 {
                break;
            }
            let owner = ctx
                .dos
                .resolve_copied_handle(&*ctx.mem, addr_from_bptr(file));
            fields.extend([owner, offset, length, mode]);
            addr += RECORD_LOCK_SIZE;
        }
        Ok(Step::Locks(fields))
    })?
    .locks();
    Ok(fields.as_chunks::<4>().0.to_vec())
}

/// `LockRecords` (`D1` = array of `struct RecordLock`, `D2` = timeout in
/// ticks, for each of them). `D0` = `DOSTRUE`/`DOSFALSE`, with `IoErr()` that of
/// the last one tried, or left alone for an empty array.
fn lock_records_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let what = "LockRecords";
    let array = ctx.cpu.data_register(DataRegister(1));
    let ticks = ctx.cpu.data_register(DataRegister(2));
    call(ctx, DOSFALSE, |ctx| {
        let records = record_array(ctx, array)?;
        let mut last = None;
        for (locked, &record) in records.iter().enumerate() {
            match lock_one(ctx, what, record, ticks)? {
                Ok(error) => last = Some(error),
                Err(error) => {
                    for &record in records[..locked].iter().rev() {
                        let _ = unlock_one(ctx, what, record)?;
                    }
                    return Ok((DOSFALSE, error.or(last)));
                }
            }
        }
        Ok((DOSTRUE, last))
    })?;
    Ok(())
}

/// `UnLockRecord` (`D1` = file, `D2` = offset, `D3` = length). `D0` =
/// `DOSTRUE`/`DOSFALSE`, with `IoErr()` set.
fn unlock_record_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let reg = |n| ctx.cpu.data_register(DataRegister(n));
    let record = [addr_from_bptr(reg(1)), reg(2), reg(3), 0];
    call(ctx, DOSFALSE, |ctx| {
        unlock_one(ctx, "UnLockRecord", record).map(answer)
    })?;
    Ok(())
}

/// `UnLockRecords` (`D1` = array of `struct RecordLock`). `D0` = `DOSFALSE` if
/// one of them wasn't locked; the others are unlocked, and `IoErr()` is that of
/// the last.
fn unlock_records_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let array = ctx.cpu.data_register(DataRegister(1));
    call(ctx, DOSFALSE, |ctx| {
        let (mut result, mut last) = (DOSTRUE, None);
        for record in record_array(ctx, array)? {
            let (one, error) = answer(unlock_one(ctx, "UnLockRecords", record)?);
            result &= one;
            last = error.or(last);
        }
        Ok((result, last))
    })?;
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
        dos.record_packets = vec![
            (0x100, RecordLock::new(8, 4, 4, 0)),
            (0x200, RecordLock::new(9, 4, 4, 0)),
        ];
        dos.forget_records(8);
        assert_eq!(dos.record_locks, [RecordLock::new(9, 0, 4, 2)]);
        assert_eq!(
            dos.record_packets,
            [(0x200, RecordLock::new(9, 4, 4, 0))],
            "nor does a packet wait for the next file at that address"
        );
    }
}
