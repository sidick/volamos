//! `ExAll`/`ExAllEnd` on a directory of a volume that a handler process serves
//! (issue #115); [`crate::dosexall`] does those of the runtime's own volumes,
//! and has what the calls are.
//!
//! The handler is asked with `ACTION_EXAMINE_ALL`, which has the call's own
//! arguments. One that does not know that packet (209) is asked entry by entry,
//! and the buffer filled here. All of this was measured on Kickstart 3.1 and 3.2
//! with `fixtures/dircalls`:
//!
//! - The packet is tried again on each call of a scan.
//! - An entry that does not fit ends the call, and is the first of the next: it
//!   was read already, and is not asked for again. If the buffer is too small
//!   for any, the call returns with no entries and more to come, for ever.
//! - `IoErr()` is that of the last packet, so 209 if there was no other.
//! - Entries start at even addresses, the comment is in front of the name, and
//!   the first `ACTION_EXAMINE_OBJECT` comes before the check of the type.
//! - `eac_MatchFunc` is asked about each entry that `eac_MatchString` lets
//!   through and that fits, once it is filled in.
//! - `ExAllEnd()` sends `ACTION_EXAMINE_ALL_END`, and if that is not known has
//!   the handler run through the rest of the directory with a pattern that
//!   matches nothing (*AmigaDOS Manual*, `ACTION_EXAMINE_ALL_END`).
//!
//! `eac_LastKey` is the address of the entry that was read ahead, and otherwise
//! the handler's.
//!
//! A call of these may take thousands of packets, so it is not made of steps as
//! the others are ([`crate::dossteps`]): [`Listing`] says how far it is, and each
//! time the call is entered again, after a packet or a hook, it goes on there. The
//! hook may use the handler too.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::dosargs::ERROR_BAD_NUMBER;
use crate::dosexall::{
    EAC_ENTRIES_OFFSET, EAC_LASTKEY_OFFSET, EAC_MATCHFUNC_OFFSET, EAC_MATCHSTRING_OFFSET,
    ED_COMMENT, ED_COMMENT_OFFSET, ED_DATA_SIZES, ED_NAME, ED_NAME_OFFSET, ED_NEXT_OFFSET,
    ED_OWNER, ED_OWNERUID_OFFSET, ED_TYPE_OFFSET, HOOK_ENTRY_OFFSET,
};
use crate::dosfile::{
    DOSFALSE, DOSTRUE, ERROR_ACTION_NOT_KNOWN, ERROR_NO_FREE_STORE, ERROR_OBJECT_WRONG_TYPE,
};
use crate::dosfilepkt::{examine_now, lock_port, send_names};
use crate::doslock::FIB_SIZE;
use crate::dossteps::{Flow, Stop, alloc, call, free, once, packet};
use crate::guestmem::{read_c_string, write_c_string};
use crate::memory::AddressSpace;
use crate::taskswitch::Retry;

const ACTION_EXAMINE_ALL: u32 = 1033;
const ACTION_EXAMINE_ALL_END: u32 = 1035;

/// `fib_FileName`, `fib_Comment` and `fib_OwnerUID`.
const FIB_NAME: u32 = 8;
const FIB_COMMENT: u32 = 144;
const FIB_OWNER: u32 = 224;

/// Where `ed_Type`, `ed_Size`, `ed_Prot` and the three of `ed_Days` come from in
/// a `FileInfoBlock`: they follow each other in an `ExAllData`.
const FIB_FIELDS: [u32; 6] = [4, 124, 116, 132, 136, 140];

/// The scan of one `ExAllControl`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Listing {
    /// The `FileInfoBlock` the entries are read into, a heap block with room for
    /// the type a hook is shown behind it; 0 until it is needed.
    fib: u32,
    /// Whether it holds an entry that is not in a buffer yet.
    ahead: bool,
    /// The call that is at work.
    call: Option<Call>,
}

impl Listing {
    /// Whether a call of `task` is under way.
    pub(crate) fn at_work(&self, task: u32) -> bool {
        self.call.is_some_and(|call| call.task == task)
    }
}

/// How far a call has got.
#[derive(Debug, Clone, Copy)]
struct Call {
    task: u32,
    next: Stage,
    /// Where the next entry goes.
    at: u32,
    /// The last one kept, or 0.
    last: u32,
    entries: u32,
    /// `dp_Res2` of the last packet.
    error: i32,
}

/// What a call does next.
#[derive(Debug, Clone, Copy)]
enum Stage {
    AskAll,
    AskObject,
    AskNext,
    /// Puts the entry read ahead in the buffer.
    Store,
}

/// Where a call stopped.
enum Ended {
    /// It is done, with this `D0` and `IoErr()`.
    With(u32, i32),
    /// The entry just written, of this size, is to be shown to the hook.
    AskHook(u32),
}

fn args<C: Cpu>(ctx: &HandlerContext<'_, C>) -> [u32; 7] {
    let reg = |n| ctx.cpu.data_register(DataRegister(n));
    [reg(1), reg(2), reg(3), reg(4), reg(5), 0, 0]
}

/// `ExAll(lock, buffer, size, type, control)`; whether `lock` is a handler's.
pub(crate) fn ex_all<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<bool, DispatchError> {
    let args = args(ctx);
    let [lock, buffer, _, _, control, ..] = args;
    let task = ctx.current_task;
    let known = ctx.dos.handlers.listings.get(&control).copied();
    let at_work = known.filter(|known| known.at_work(task));
    let mut listing = match at_work {
        Some(listing) => listing,
        None => {
            if lock_port(ctx.dos, ctx.mem, lock).is_none() {
                return Ok(false);
            }
            // A key that is not the block's: a new scan, the old one given up.
            let key = ctx.mem.read_u32(control + EAC_LASTKEY_OFFSET);
            let known = match known {
                Some(known) if known.fib != key => {
                    let _ = ctx.heap.free(known.fib);
                    ctx.dos.handlers.listings.remove(&control);
                    None
                }
                known => known,
            };
            Listing {
                fib: known.map_or(0, |known| known.fib),
                ahead: known.is_some_and(|known| known.ahead),
                call: Some(Call {
                    task,
                    next: Stage::AskAll,
                    at: buffer,
                    last: 0,
                    entries: 0,
                    error: 0,
                }),
            }
        }
    };
    let ended = match list(ctx, args, &mut listing) {
        Err(Stop::Fatal(error)) => return Err(error),
        Err(Stop::Dos(code)) => Ended::With(DOSFALSE, code),
        Err(_) => {
            ctx.dos.handlers.listings.insert(control, listing);
            return Ok(true);
        }
        Ok(ended) => ended,
    };
    let ended = match ended {
        Ended::AskHook(size) => {
            ctx.dos.handlers.listings.insert(control, listing);
            match ask_hook(ctx, args, listing, size) {
                None => return Ok(true),
                Some(code) => (DOSFALSE, code),
            }
        }
        Ended::With(more, code) => (more, code),
    };
    listing.call = None;
    if ended.0 != 0 && listing.ahead {
        ctx.dos.handlers.listings.insert(control, listing);
    } else {
        ctx.dos.handlers.listings.remove(&control);
        if listing.fib != 0 {
            let _ = ctx.heap.free(listing.fib);
        }
    }
    ctx.cpu.set_data_register(DataRegister(0), ended.0);
    ctx.dos.set_io_err(ended.1);
    Ok(true)
}

/// Goes on with the call `listing` is at.
fn list<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    args: [u32; 7],
    listing: &mut Listing,
) -> Flow<Ended> {
    let what = "ExAll";
    let [lock, buffer, size, kind, control, ..] = args;
    let end = u64::from(buffer) + u64::from(size);
    let call = listing.call.as_mut().expect("it is at work");
    let check_type = || {
        if (ED_NAME..=ED_OWNER).contains(&kind) {
            Ok(())
        } else {
            Err(Stop::Dos(ERROR_BAD_NUMBER))
        }
    };
    let port = |ctx: &HandlerContext<'_, C>| lock_port(ctx.dos, ctx.mem, lock).unwrap_or(0);
    loop {
        match call.next {
            Stage::AskAll => {
                let port = port(ctx);
                let reply = send_names(ctx, what, port, ACTION_EXAMINE_ALL, args, &[])?;
                let (more, code) = (reply.res1, reply.res2 as i32);
                if more != 0 || code != ERROR_ACTION_NOT_KNOWN {
                    return Ok(Ended::With(more, code));
                }
                call.error = code;
                ctx.mem.write_u32(control + EAC_ENTRIES_OFFSET, 0);
                if listing.ahead {
                    check_type()?;
                    call.next = Stage::Store;
                    continue;
                }
                listing.fib = ctx
                    .heap
                    .alloc(&mut *ctx.mem, FIB_SIZE + 4)
                    .map_err(|_| Stop::Dos(ERROR_NO_FREE_STORE))?;
                for i in 0..FIB_SIZE {
                    ctx.mem.write_u8(listing.fib + i, 0);
                }
                call.next = Stage::AskObject;
            }
            Stage::AskObject => {
                let (_, dir) = examine_now(ctx, what, lock, listing.fib, false, |_, _| true)?;
                if dir <= 0 {
                    return Err(Stop::Dos(ERROR_OBJECT_WRONG_TYPE));
                }
                check_type()?;
                call.next = Stage::AskNext;
            }
            Stage::AskNext => {
                let pattern = match ctx.mem.read_u32(control + EAC_MATCHSTRING_OFFSET) {
                    0 => None,
                    mut at => Some(crate::dospattern::decode_from_mem(ctx.mem, &mut at)),
                };
                // The end of the directory is an error too.
                examine_now(ctx, what, lock, listing.fib, true, |name, _| {
                    match &pattern {
                        None => true,
                        // One that is no pattern matches nothing.
                        Some(None) => false,
                        Some(Some(node)) => crate::dospattern::full_match(node, name, true),
                    }
                })?;
                call.error = 0;
                listing.ahead = true;
                call.next = Stage::Store;
            }
            Stage::Store => {
                let Some(size) = store(ctx, listing.fib, call.at, end, kind) else {
                    ctx.mem.write_u32(control + EAC_LASTKEY_OFFSET, listing.fib);
                    return Ok(Ended::With(DOSTRUE, call.error));
                };
                listing.ahead = false;
                call.next = Stage::AskNext;
                if ctx.mem.read_u32(control + EAC_MATCHFUNC_OFFSET) != 0 {
                    return Ok(Ended::AskHook(size));
                }
                call.keep(ctx, control, size);
            }
        }
    }
}

impl Call {
    /// Adds the entry just written, of `size` bytes, to the chain.
    fn keep<C: Cpu>(&mut self, ctx: &mut HandlerContext<'_, C>, control: u32, size: u32) {
        if self.last != 0 {
            ctx.mem.write_u32(self.last + ED_NEXT_OFFSET, self.at);
        }
        self.last = self.at;
        self.at += size;
        self.entries += 1;
        ctx.mem
            .write_u32(control + EAC_ENTRIES_OFFSET, self.entries);
    }
}

/// Writes the entry in the block at `fib` to `at`, as far as `kind` goes, and
/// gives its size; `None` if that is past `end`.
fn store<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    fib: u32,
    at: u32,
    end: u64,
    kind: u32,
) -> Option<u32> {
    let name = read_c_string(ctx.mem, fib + FIB_NAME);
    let comment = read_c_string(ctx.mem, fib + FIB_COMMENT);
    let fixed = ED_DATA_SIZES[kind as usize];
    let comment_size = if kind >= ED_COMMENT {
        comment.len() as u32 + 1
    } else {
        0
    };
    let size = (fixed + comment_size + name.len() as u32 + 1).next_multiple_of(2);
    if u64::from(at) + u64::from(size) > end {
        return None;
    }
    ctx.mem.write_u32(at + ED_NEXT_OFFSET, 0);
    ctx.mem
        .write_u32(at + ED_NAME_OFFSET, at + fixed + comment_size);
    write_c_string(ctx.mem, at + fixed + comment_size, &name);
    for (i, field) in FIB_FIELDS.into_iter().enumerate() {
        let to = ED_TYPE_OFFSET + 4 * i as u32;
        if to < fixed {
            let value = ctx.mem.read_u32(fib + field);
            ctx.mem.write_u32(at + to, value);
        }
    }
    if kind >= ED_COMMENT {
        ctx.mem.write_u32(at + ED_COMMENT_OFFSET, at + fixed);
        write_c_string(ctx.mem, at + fixed, &comment);
    }
    if kind >= ED_OWNER {
        let owner = ctx.mem.read_u32(fib + FIB_OWNER);
        ctx.mem.write_u32(at + ED_OWNERUID_OFFSET, owner);
    }
    Some(size)
}

/// Has `eac_MatchFunc` run on the entry just written, after which the call is
/// entered again; an `IoErr()` code if it can't be.
fn ask_hook<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    args: [u32; 7],
    listing: Listing,
    size: u32,
) -> Option<i32> {
    let [_, _, _, kind, control, ..] = args;
    let hook = ctx.mem.read_u32(control + EAC_MATCHFUNC_OFFSET);
    let entry = ctx.mem.read_u32(hook.wrapping_add(HOOK_ENTRY_OFFSET));
    if entry == 0 {
        return Some(ERROR_BAD_NUMBER);
    }
    // A call from PowerPC code has no place in 68k code to go back to.
    let Retry::At(again) = ctx.retry() else {
        return Some(ERROR_ACTION_NOT_KNOWN);
    };
    let at = listing.call.expect("it is at work").at;
    let shown_kind = listing.fib + FIB_SIZE;
    ctx.mem.write_u32(shown_kind, kind);
    let (a2, a6) = (AddressRegister(2), AddressRegister(6));
    let saved = [a2, a6].map(|reg| ctx.cpu.address_register(reg));
    ctx.cpu.set_address_register(AddressRegister(0), hook);
    ctx.cpu.set_address_register(AddressRegister(1), at);
    ctx.cpu.set_address_register(a2, shown_kind);
    ctx.continuations
        .trampoline(ctx.cpu, ctx.mem, entry, move |ctx| {
            // The low word, as in crate::dosexall.
            let keep = ctx.cpu.data_register(DataRegister(0)) as u16 != 0;
            if keep && let Some(mut listing) = ctx.dos.handlers.listings.remove(&control) {
                if let Some(call) = listing.call.as_mut() {
                    call.keep(ctx, control, size);
                }
                ctx.dos.handlers.listings.insert(control, listing);
            }
            for (reg, value) in [a2, a6].into_iter().zip(saved) {
                ctx.cpu.set_address_register(reg, value);
            }
            for (n, arg) in (1..=5).zip(args) {
                ctx.cpu.set_data_register(DataRegister(n), arg);
            }
            ctx.cpu.set_pc(again);
            ctx.continuations.skip_epilogue_once();
            Ok(())
        });
    None
}

/// `ExAllEnd(lock, buffer, size, type, control)`; whether `lock` is a handler's.
pub(crate) fn ex_all_end<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<bool, DispatchError> {
    let what = "ExAllEnd";
    let args = args(ctx);
    let [lock, _, _, _, control, ..] = args;
    let under_way = ctx.dos.handlers.steps.contains_key(&ctx.current_task);
    if !under_way && lock_port(ctx.dos, ctx.mem, lock).is_none() {
        return Ok(false);
    }
    call(ctx, DOSFALSE, |ctx| {
        let (port, pattern) = once(ctx, |ctx| {
            (
                lock_port(ctx.dos, ctx.mem, lock).unwrap_or(0),
                ctx.mem.read_u32(control + EAC_MATCHSTRING_OFFSET),
            )
        })?;
        let ended = packet(ctx, what, port, ACTION_EXAMINE_ALL_END, args, &[])?;
        let mut code = ended.1 as i32;
        if ended.0 == 0 && code == ERROR_ACTION_NOT_KNOWN {
            // A name no file has.
            let nothing = alloc(ctx, 2)?;
            once(ctx, |ctx| {
                ctx.mem.write_u8(nothing, 1);
                let field = control + EAC_MATCHSTRING_OFFSET;
                ctx.mem.write_u32(field, nothing);
                (0, 0)
            })?;
            code = match packet(ctx, what, port, ACTION_EXAMINE_ALL, args, &[]) {
                Ok((_, code)) => code as i32,
                // The control block is the program's again all the same.
                Err(Stop::Dos(code)) => code,
                Err(stop) => return Err(stop),
            };
            let field = control + EAC_MATCHSTRING_OFFSET;
            ctx.mem.write_u32(field, pattern);
            free(ctx, nothing)?;
        }
        if let Some(listing) = ctx.dos.handlers.listings.remove(&control) {
            let _ = ctx.heap.free(listing.fib);
        }
        Ok((DOSFALSE, Some(code)))
    })
}
