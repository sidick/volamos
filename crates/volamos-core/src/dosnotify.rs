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
//! Real `StartNotify`/`EndNotify` register and deregister a
//! `struct NotifyRequest` watching a file or directory for changes,
//! optionally signalling the caller (`NRF_SEND_SIGNAL`) or sending a
//! message (`NRF_SEND_MESSAGE`) when it does. This runtime has no
//! filesystem-change notification machinery at all -- nothing here
//! ever mutates a watched path out from under the guest except the
//! guest's own calls, which it could just as easily poll for -- so
//! there is nothing to actually deliver.
//!
//! Unlike `exec.library`'s interrupt-registration stubs
//! ([`crate::execint`]), refusing outright is the wrong call here:
//! `StartNotify` has a real, documented failure return (`DOSFALSE`,
//! `IoErr()` set), so a caller that only wants a "please tell me if
//! this changes" best-effort hint -- `ixemul.library`'s `ix_init.c`
//! watches `ENV:` to reload settings on change -- is written to
//! tolerate it failing and just never gets notified, matching a real
//! `StartNotify` call for a device/path that doesn't support
//! notification (a name on no volume at all is error 218, as there). `EndNotify` always succeeds on real AmigaOS once its
//! request is already pending (nothing to signal, nothing to undo),
//! so it just returns `DOSTRUE` unconditionally. Found needed running
//! a real `ixemul.library` 80.1-linked program (issue #178).

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::ERROR_DEVICE_NOT_MOUNTED;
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

/// Packet types (`<dos/dosextens.h>`).
const ACTION_ADD_NOTIFY: u32 = 4097;
const ACTION_REMOVE_NOTIFY: u32 = 4098;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// `ERROR_ACTION_NOT_KNOWN` (`<dos/dos.h>`): the real code a device or
/// handler returns for a request it doesn't implement, which is
/// exactly this runtime's situation -- no notification machinery on
/// its own volumes.
const ERROR_ACTION_NOT_KNOWN: i32 = crate::dosfile::ERROR_ACTION_NOT_KNOWN;

/// `struct NotifyRequest` (`<dos/notify.h>`).
const NR_NAME: u32 = 0;
const NR_FULL_NAME: u32 = 4;
const NR_FLAGS: u32 = 12;
const NR_PORT: u32 = 16;
const NR_MSG_COUNT: u32 = 40;
const NR_HANDLER: u32 = 44;

/// In `nr_Flags`: a change is a message to `nr_Port`.
const NRF_SEND_MESSAGE: u32 = 1;

/// `struct NotifyMessage`, and what such a message has in the first two.
const NM_CLASS: u32 = 20;
const NM_CODE: u32 = 24;
const NM_NREQ: u32 = 26;
const NM_SIZE: u32 = 38;
const NOTIFY_CLASS: u32 = 0x4000_0000;
const NOTIFY_CODE: u16 = 0x1234;

/// The longest name `nr_FullName` is made of.
const MAX_FULL_NAME: u32 = 1024;

/// `StartNotify` (`D1` = `struct NotifyRequest *`). `D0` = `DOSTRUE`/`DOSFALSE`,
/// with `IoErr()` set: what the handler of the name says, and
/// `ERROR_ACTION_NOT_KNOWN` on the runtime's own volumes.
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
    if request != 0 {
        // For an `EndNotify` that is called all the same.
        ctx.mem.write_u32(request + NR_HANDLER, 0);
    }
    let vfs = ctx.dos.vfs.as_ref();
    let resolved = vfs.map(|vfs| vfs.resolve(&guest_name(&name), ResolveMode::ParentMustExist));
    ctx.dos.set_io_err(
        if let Some(Err(VfsError::UnknownVolume { .. })) = resolved {
            ERROR_DEVICE_NOT_MOUNTED
        } else {
            ERROR_ACTION_NOT_KNOWN
        },
    );
    ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
    Ok(())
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
        let mut path = dir.map_err(Stop::Dos)?;
        if !path.ends_with(b":") {
            path.push(b'/');
        }
        let rest = name.iter().position(|&c| c == b':').map_or(0, |at| at + 1);
        path.extend(&name[rest..]);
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
            reply_msg(ctx, node);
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
    fn end_notify_always_succeeds() {
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, 0); // D1 = NotifyRequest * (unused)
        push_jsr(&mut words, 6, -894); // EndNotify(a6)
        words.push(RTS);

        assert_eq!(run_and_get_d0(words), DOSTRUE);
    }
}
