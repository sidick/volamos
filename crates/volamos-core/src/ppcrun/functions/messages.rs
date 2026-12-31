//! Message ports and messages for PowerPC code, and the messages that go from
//! one processor to the other, with the 68k's `AllocXMsg`, `FreeXMsg` and
//! `PutXMsg` (issue #709).
//!
//! # One kind of port
//!
//! A `struct MsgPortPPC` starts with an exec `struct MsgPort`, and only one of
//! the two sides of a process runs at a time. So exec's own code delivers all
//! messages ([`execlist::send_message`]), wherever they come from and go to:
//! the `mp_SigTask` of a PowerPC port is a `struct TaskPPC`, which that can
//! signal too. The port's private list and semaphore, with which the real
//! library keeps the processors and its exception handlers apart, are set up
//! and not used.
//!
//! It is "forbidden to access PPC message ports by the standard exec message
//! handling routines", but for `ReplyMsg`, with which a 68k task replies to a
//! message from a PowerPC one. `PutMsg`, `GetMsg` and `WaitPort` would do as
//! well here, but a device or a file system that replies to such a port does
//! not signal its task: exec can't on an Amiga either.
//!
//! # Messages between the processors
//!
//! The autodoc wants them allocated, sent and freed with functions of their
//! own, for the sake of the caches. In between they are as others, but for the
//! type of their node, of which "any assumptions about the value" are "ILLEGAL".
//! Either side may free them, "since V14". They don't belong to a task: one
//! that is under way stays when its sender ends.
//!
//! # Ground truth
//!
//! `powerpc.doc` and `powerpc/portsPPC.h`, as for [`super`]. The latter has the
//! results of `PutPublicMsgPPC` and `AddUniquePortPPC`, which are not in the
//! autodoc.

use super::{alloc_signal_ppc, answer, argument, failed, free_signal_ppc, public_node, renamed};
use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::execlist::{
    self, LIST_SIZE, LN_NAME, LN_TYPE, MESSAGE_HEADER_SIZE, MN_LENGTH, MN_REPLYPORT, MP_MSGLIST,
    MP_SIGBIT, MSGPORT_SIGBIT_PLACEHOLDER, MSGPORT_SIZE, NT_MESSAGE, NT_REPLYMSG, first_node,
    init_list_header, init_msg_port_fields, send_message,
};
use crate::execmem::{
    MEMF_CLEAR, alloc_aligned_block, free_aligned_block, poison_allocation_edges,
    poison_freed_block,
};
use crate::execsem::{SIGNAL_SEMAPHORE_SIZE, init_semaphore_impl};
use crate::exectask::{TC_SIGRECVD, TC_SIGWAIT, wait_for_signals};
use crate::memory::AddressSpace;
use crate::ppcrun::pass_to_ppc;

/// `NT_MSGPORTPPC` (`powerpc/portsPPC.h`).
const NT_MSGPORTPPC: u8 = 101;
/// `NT_FREEMSG` (`exec/nodes.h`): replied to, with no reply port.
const NT_FREEMSG: u8 = 6;
/// A message under way from the 68k, and one from the PowerPC: PiStorm's
/// numbers.
const NT_XMSG68K: u8 = 102;
const NT_XMSGPPC: u8 = 103;

/// `struct MsgPortPPC`: `mp_IntMsg` and `mp_Semaphore` come after the exec
/// port, and the latter has a long and a word after exec's.
const INT_MSG: u32 = MSGPORT_SIZE;
const SEMAPHORE: u32 = INT_MSG + LIST_SIZE;
const MSGPORTPPC_SIZE: u32 = SEMAPHORE + SIGNAL_SEMAPHORE_SIZE + 6;

/// `CreateMsgPortPPC` (LVO -600). `r3` = the port, with a signal of the
/// caller's, or 0.
pub(super) fn create_msg_port_ppc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let task_ppc = ctx.ppc.pair(task).task_ppc;
    let Ok(port) = ctx.heap.alloc(&mut *ctx.mem, MSGPORTPPC_SIZE) else {
        answer(ctx, 0);
        return Ok(());
    };
    ctx.ppc.state(task).gpr[4] = u32::MAX;
    alloc_signal_ppc(ctx)?;
    let signal = ctx.ppc.state(task).gpr[3];
    if signal >= 32 {
        ctx.heap.free(port).expect("it was just allocated");
        answer(ctx, 0);
        return Ok(());
    }
    for offset in 0..MSGPORTPPC_SIZE {
        ctx.mem.write_u8(port + offset, 0);
    }
    init_msg_port_fields(ctx.mem, port, task_ppc);
    ctx.mem.write_u8(port + LN_TYPE, NT_MSGPORTPPC);
    ctx.mem.write_u8(port + MP_SIGBIT, signal as u8);
    init_list_header(ctx.mem, port + INT_MSG);
    init_semaphore_impl(ctx.mem, port + SEMAPHORE);
    poison_allocation_edges(ctx, port, false);
    answer(ctx, port);
    Ok(())
}

/// `DeleteMsgPortPPC` (LVO -606: `r4` = port, or `NULL`).
pub(super) fn delete_msg_port_ppc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let port = argument(ctx, 0);
    if port == 0 {
        return Ok(());
    }
    if ctx.heap.size_of_live_alloc(port).is_none() {
        let message = format!("{port:#010x} is not a live port (never created, or deleted)");
        return Err(failed("DeleteMsgPortPPC", -606, message));
    }
    let task = ctx.current_task;
    let signal = ctx.mem.read_u8(port + MP_SIGBIT);
    ctx.ppc.state(task).gpr[4] = signal.into();
    free_signal_ppc(ctx)?;
    poison_freed_block(ctx, port);
    ctx.heap.free(port).expect("it is live");
    Ok(())
}

/// `AddPortPPC` (LVO -612: `r4` = port, or `NULL`). Unlike exec's it leaves
/// the messages there: `CreateMsgPortPPC` has set up the list.
pub(super) fn add_port_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = argument(ctx, 0);
    let list = ctx.ppc.port_list;
    if port != 0 && !execlist::is_on_list(ctx.mem, list, port) {
        execlist::enqueue_impl(ctx.mem, list, port);
    }
    Ok(())
}

/// `AddUniquePortPPC` (LVO -852: `r4` = port). `r3` = `UNIPORT_SUCCESS`, or
/// `UNIPORT_NOTUNIQUE` if there is one with that name already.
pub(super) fn add_unique_port_ppc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    const UNIPORT_SUCCESS: u32 = -1i32 as u32;
    const UNIPORT_NOTUNIQUE: u32 = 0;
    let port = argument(ctx, 0);
    let name = ctx.mem.read_u32(port.wrapping_add(LN_NAME));
    if public_node(ctx, ctx.ppc.port_list, name) != 0 {
        answer(ctx, UNIPORT_NOTUNIQUE);
        return Ok(());
    }
    add_port_ppc(ctx)?;
    answer(ctx, UNIPORT_SUCCESS);
    Ok(())
}

/// `RemPortPPC` (LVO -618: `r4` = port, or `NULL`).
pub(super) fn rem_port_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = argument(ctx, 0);
    execlist::rem_port_impl(ctx.mem, ctx.ppc.port_list, port);
    Ok(())
}

/// `FindPortPPC` (LVO -624: `r4` = name). `r3` = the port, or 0.
pub(super) fn find_port_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = argument(ctx, 0);
    let found = public_node(ctx, ctx.ppc.port_list, name);
    answer(ctx, found);
    Ok(())
}

/// `WaitPortPPC` (LVO -630: `r4` = port). `r3` = the first message, which
/// stays there.
///
/// As exec's, it waits for the port's signal while there is none, and so takes
/// the signal then, and leaves it if there is a message at once.
pub(super) fn wait_port_ppc<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let port = argument(ctx, 0);
    let task = ctx.current_task;
    let task_ppc = ctx.ppc.pair(task).task_ppc;
    let signal = ctx.mem.read_u8(port + MP_SIGBIT);
    let mask = 1u32.checked_shl(signal.into()).unwrap_or(0);
    loop {
        if let Some(message) = first_node(ctx.mem, port + MP_MSGLIST) {
            if mask != 0 && ctx.mem.read_u32(task_ppc + TC_SIGWAIT) == mask {
                // It was woken, and this is the call made again.
                pass_to_ppc(ctx.mem, task, task_ppc);
                let received = ctx.mem.read_u32(task_ppc + TC_SIGRECVD);
                ctx.mem.write_u32(task_ppc + TC_SIGRECVD, received & !mask);
                ctx.mem.write_u32(task_ppc + TC_SIGWAIT, 0);
            }
            answer(ctx, message);
            return Ok(());
        }
        if mask == 0 || signal == MSGPORT_SIGBIT_PLACEHOLDER {
            let message = format!("nothing can wake it: the port {port:#010x} has no signal");
            return Err(failed("WaitPortPPC", -630, message));
        }
        ctx.mem.write_u32(task_ppc + TC_SIGWAIT, mask);
        let signals = wait_for_signals(ctx, task_ppc, mask, None)
            .map_err(|error| renamed(error, "WaitPortPPC", -630))?;
        if signals.is_none() {
            return Ok(());
        }
    }
}

/// `PutMsgPPC` (LVO -636: `r4` = port, `r5` = message).
pub(super) fn put_msg_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (port, message) = (argument(ctx, 0), argument(ctx, 1));
    send_message(ctx, port, message, NT_MESSAGE)
}

/// `PutPublicMsgPPC` (LVO -846: `r4` = the port's name, `r5` = message). `r3` =
/// `PUBMSG_SUCCESS`, or `PUBMSG_NOPORT`.
pub(super) fn put_public_msg_ppc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    const PUBMSG_SUCCESS: u32 = -1i32 as u32;
    const PUBMSG_NOPORT: u32 = 0;
    let (name, message) = (argument(ctx, 0), argument(ctx, 1));
    let port = public_node(ctx, ctx.ppc.port_list, name);
    if port == 0 {
        answer(ctx, PUBMSG_NOPORT);
        return Ok(());
    }
    answer(ctx, PUBMSG_SUCCESS);
    send_message(ctx, port, message, NT_MESSAGE)
}

/// `GetMsgPPC` (LVO -642: `r4` = port). `r3` = the first message, or 0.
pub(super) fn get_msg_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = argument(ctx, 0);
    let message = execlist::rem_head_impl(ctx.mem, port + MP_MSGLIST);
    answer(ctx, message);
    Ok(())
}

/// `ReplyMsgPPC` (LVO -648: `r4` = message). A message from the 68k goes to
/// its exec port.
pub(super) fn reply_msg_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let message = argument(ctx, 0);
    reply_to(ctx, message)
}

/// Sends `message` back to its reply port, if it has one.
pub(in crate::ppcrun) fn reply_to<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    message: u32,
) -> Result<(), DispatchError> {
    if crate::dosnotify::replied(ctx, message) {
        return Ok(());
    }
    match ctx.mem.read_u32(message.wrapping_add(MN_REPLYPORT)) {
        0 => {
            ctx.mem.write_u8(message + LN_TYPE, NT_FREEMSG);
            Ok(())
        }
        port => send_message(ctx, port, message, NT_REPLYMSG),
    }
}

/// `SetReplyPortPPC` (LVO -708: `r4` = message, `r5` = port, or `NULL`). `r3` =
/// the one before.
pub(super) fn set_reply_port_ppc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let (message, port) = (argument(ctx, 0), argument(ctx, 1));
    let old = ctx.mem.read_u32(message.wrapping_add(MN_REPLYPORT));
    ctx.mem.write_u32(message + MN_REPLYPORT, port);
    answer(ctx, old);
    Ok(())
}

// --- Between the processors ---

/// `AllocXMsg` and `AllocXMsgPPC`: a message with `body_size` bytes after its
/// header, all 0, or 0. `mn_Length` is the size of both, for which "max.
/// 65535-MN_SIZE" leaves room; PiStorm's library rounds it up to 32 bytes.
fn alloc_xmsg<C: Cpu>(ctx: &mut HandlerContext<'_, C>, body_size: u32, reply_port: u32) -> u32 {
    /// A cache line, as `AllocVec32`'s.
    const ALIGN: u32 = 32;
    let Ok(length) = u16::try_from(body_size.saturating_add(MESSAGE_HEADER_SIZE)) else {
        return 0;
    };
    let Some(message) = alloc_aligned_block(ctx, length.into(), MEMF_CLEAR, ALIGN) else {
        return 0;
    };
    ctx.mem.write_u8(message + LN_TYPE, NT_MESSAGE);
    ctx.mem.write_u32(message + MN_REPLYPORT, reply_port);
    ctx.mem.write_u16(message + MN_LENGTH, length);
    message
}

/// `FreeXMsg` and `FreeXMsgPPC`, for a message from either side, or `NULL`.
fn free_xmsg<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    message: u32,
    name: &str,
    lvo: i32,
) -> Result<(), DispatchError> {
    ctx.ppc.forget_block(message);
    if message == 0 || free_aligned_block(ctx, message) {
        return Ok(());
    }
    let text = format!(
        "{message:#010x} is not a live message (not from AllocXMsg or AllocXMsgPPC, or already \
         freed)"
    );
    Err(failed(name, lvo, text))
}

/// `AllocXMsgPPC` (LVO -666: `r4` = size of the body, `r5` = reply port, or
/// `NULL`). `r3` = the message, or 0.
pub(super) fn alloc_xmsg_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (body_size, reply_port) = (argument(ctx, 0), argument(ctx, 1));
    let message = alloc_xmsg(ctx, body_size, reply_port);
    answer(ctx, message);
    Ok(())
}

/// `FreeXMsgPPC` (LVO -672: `r4` = message).
pub(super) fn free_xmsg_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let message = argument(ctx, 0);
    free_xmsg(ctx, message, "FreeXMsgPPC", -672)
}

/// `PutXMsgPPC` (LVO -678: `r4` = exec port, `r5` = message).
pub(super) fn put_xmsg_ppc<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (port, message) = (argument(ctx, 0), argument(ctx, 1));
    send_message(ctx, port, message, NT_XMSGPPC)
}

/// `AllocXMsg` (LVO -72: `D0` = size of the body, `A0` = reply port, or
/// `NULL`). `D0` = the message, or 0.
pub(crate) fn alloc_xmsg_68k<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let body_size = ctx.cpu.data_register(DataRegister(0));
    let reply_port = ctx.cpu.address_register(AddressRegister(0));
    let message = alloc_xmsg(ctx, body_size, reply_port);
    ctx.cpu.set_data_register(DataRegister(0), message);
    Ok(())
}

/// `FreeXMsg` (LVO -78: `A0` = message).
pub(crate) fn free_xmsg_68k<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let message = ctx.cpu.address_register(AddressRegister(0));
    free_xmsg(ctx, message, "FreeXMsg", -78)
}

/// `PutXMsg` (LVO -84: `A0` = PowerPC port, `A1` = message).
pub(crate) fn put_xmsg_68k<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(0));
    let message = ctx.cpu.address_register(AddressRegister(1));
    send_message(ctx, port, message, NT_XMSG68K)
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::*;
    use super::super::tests::*;
    use super::*;
    use crate::guestmem::write_c_string;
    use Arg::{Is, Of, Past};

    const BASE_IN_ARGS: u32 = SECOND_ARGS + crate::ppcrun::pp::REGS + 4 * 14;
    /// Where the 68k process has its port, and other things.
    const PORT: u32 = OTHERS;
    const MESSAGE: u32 = OTHERS + 4;
    const REPLY: u32 = OTHERS + 8;
    const NAME: u32 = SCRATCH + 0x40;
    const COPY: u32 = SCRATCH + 0x60;
    const BODY: u32 = MESSAGE_HEADER_SIZE;

    // 68k code.
    fn from(opcode: u16, address: u32) -> Vec<u16> {
        [&[opcode][..], &high(address)].concat()
    }
    /// movea.l address,aN
    fn a_from(n: u16, address: u32) -> Vec<u16> {
        from(0x2079 | n << 9, address)
    }
    /// move.l d0,address
    fn d0_to(address: u32) -> Vec<u16> {
        from(0x23C0, address)
    }
    fn exec(lvo: i32) -> Vec<u16> {
        [&[0x2C78, 4][..], &call(lvo)].concat()
    }
    fn powerpc(lvo: i32) -> Vec<u16> {
        [&a_from(6, BASE_IN_ARGS)[..], &call(lvo)].concat()
    }
    /// The 68k's port, in [`PORT`].
    fn create_port() -> Vec<u16> {
        [exec(-666), d0_to(PORT)].concat()
    }
    /// Its first message, in [`REPLY`] and `a1`.
    fn receive() -> Vec<u16> {
        [
            a_from(0, PORT),
            exec(-384), // WaitPort
            a_from(0, PORT),
            exec(-372), // GetMsg
            d0_to(REPLY),
            vec![0x2240], // movea.l d0,a1
        ]
        .concat()
    }

    #[test]
    fn the_68k_sends_a_message_and_gets_the_reply() {
        let first: &[Call<'_>] = &[
            ("CreateMsgPortPPC", &[]),
            ("WaitPortPPC", &[Of(0)]),
            // The port's signal is gone with the wait.
            ("SetSignalPPC", &[Is(0), Is(0)]),
            ("GetMsgPPC", &[Of(0)]),
            ("GetMsgPPC", &[Of(0)]),
            ("CopyMemPPC", &[Of(3), Is(COPY), Is(BODY + 8)]),
            ("CopyMemPPC", &[Is(FIRST), Past(3, BODY + 4), Is(4)]),
            ("ReplyMsgPPC", &[Of(3)]),
            ("DeleteMsgPortPPC", &[Of(0)]),
        ];
        let second = [
            create_port(),
            until(RESULTS),
            a_from(0, PORT),
            set_d(0, 8).to_vec(),
            powerpc(-72), // AllocXMsg
            d0_to(MESSAGE),
            vec![0x2240, 0x237C, 0x1234, 0x5678, BODY as u16], // move.l #,20(a1)
            a_from(0, RESULTS),
            powerpc(-84), // PutXMsg
            receive(),
            vec![RTS],
        ]
        .concat();
        let rt = finish(beside(first, &second, &[], |_| {}));
        let mem = rt.memory();
        let [port, waited, pending, message, none] = results(&rt);
        let sent = mem.read_u32(MESSAGE);
        assert!(port != 0 && sent != 0);
        assert_eq!([waited, message, none, pending], [sent, sent, 0, 0]);
        assert_eq!(sent % 32, 0);
        // What the PowerPC got.
        assert_ne!(mem.read_u8(COPY + LN_TYPE), NT_REPLYMSG);
        assert_eq!(mem.read_u16(COPY + MN_LENGTH), 28);
        assert_eq!(mem.read_u32(COPY + BODY), 0x1234_5678);
        // And the 68k.
        assert_eq!(mem.read_u32(REPLY), sent);
        assert_eq!(mem.read_u8(sent + LN_TYPE), NT_REPLYMSG);
        assert_eq!(mem.read_u32(sent + BODY + 4), mem.read_u32(FIRST));
        // The port's signal is free again.
        let allocated = mem.read_u32(mem.read_u32(FIRST) + crate::exectask::TC_SIGALLOC);
        assert_eq!(allocated, 0xFFFF);
    }

    /// The 68k gets the message of a `StartNotify`, and PowerPC code replies.
    #[test]
    fn a_reply_to_a_notification_counts() {
        const REQUEST: u32 = SCRATCH + 0x90;
        const NR_MSG_COUNT: u32 = REQUEST + 40;
        let first: &[Call<'_>] = &[(UNTIL, &[Is(REPLY)]), ("ReplyMsgPPC", &[at(REPLY)])];
        let second = [
            create_port(),
            d0_to(REQUEST + 16), // nr_Port
            set_a(6, crate::dispatch::DOS_LIBRARY_BASE).to_vec(),
            set_d(1, REQUEST).to_vec(),
            call(-888).to_vec(), // StartNotify
            receive(),
            vec![RTS],
        ]
        .concat();
        let mut rt = beside(first, &second, &[], |mem| {
            write_c_string(mem, NAME, b"file");
            mem.write_u32(REQUEST, NAME);
            // NRF_SEND_MESSAGE, NRF_WAIT_REPLY and NRF_NOTIFY_INITIAL
            mem.write_u32(REQUEST + 12, 1 | 8 | 16);
        });
        let config = crate::vfs::VfsConfig {
            volumes: vec![("SYS".to_string(), std::env::temp_dir())],
            cwd: "SYS:".to_string(),
            ..Default::default()
        };
        rt.set_vfs(crate::vfs::Vfs::new(config).unwrap());
        let mut rt = finish(rt);
        let message = rt.memory().read_u32(REPLY);
        assert_ne!(message, 0);
        assert_eq!(rt.memory().read_u32(NR_MSG_COUNT), 0);
        assert_eq!(rt.heap_mut().size_of_live_alloc(message), None);
    }

    #[test]
    fn the_ppc_sends_a_message_and_gets_the_reply() {
        let first: &[Call<'_>] = &[
            ("CreateMsgPortPPC", &[]),
            ("AllocXMsgPPC", &[Is(8), Of(0)]),
            (UNTIL, &[Is(PORT)]),
            ("PutXMsgPPC", &[Of(2), Of(1)]),
            ("WaitPortPPC", &[Of(0)]),
            ("SetSignalPPC", &[Is(0), Is(0)]),
            ("GetMsgPPC", &[Of(0)]),
            ("CopyMemPPC", &[Of(6), Is(COPY), Is(BODY + 8)]),
            ("FreeXMsgPPC", &[Of(6)]),
        ];
        let second = [
            create_port(),
            receive(),
            vec![0x237C, 0x1234, 0x5678, BODY as u16], // move.l #,20(a1)
            exec(-378),                                // ReplyMsg
            vec![RTS],
        ]
        .concat();
        let rt = finish(beside(first, &second, &[], |_| {}));
        let mem = rt.memory();
        let [port, message, _, _, waited, pending, reply] = results(&rt);
        assert!(port != 0 && message != 0);
        assert_eq!(mem.read_u32(REPLY), message);
        assert_eq!([waited, reply, pending], [message, message, 0]);
        assert_eq!(mem.read_u8(COPY + LN_TYPE), NT_REPLYMSG);
        assert_eq!(mem.read_u32(COPY + BODY), 0x1234_5678);
    }

    /// Between two PowerPC tasks, through a public port.
    #[test]
    fn ppc_tasks_send_messages_to_public_ports() {
        const NO_PORT: u32 = 0;
        const YES: u32 = u32::MAX;
        let first: &[Call<'_>] = &[
            ("CreateMsgPortPPC", &[]),
            ("CopyMemPPC", &[Is(NAME + 0x10), Past(0, LN_NAME), Is(4)]),
            ("PutPublicMsgPPC", &[Is(NAME), Is(COPY)]),
            ("AddPortPPC", &[Of(0)]),
            ("AddUniquePortPPC", &[Of(0)]),
            ("FindPortPPC", &[Is(NAME)]),
            ("WaitPortPPC", &[Of(0)]),
            ("GetMsgPPC", &[Of(0)]),
            ("ReplyMsgPPC", &[Of(7)]),
            ("RemPortPPC", &[Of(0)]),
            ("FindPortPPC", &[Is(NAME)]),
            ("AddUniquePortPPC", &[Of(0)]),
        ];
        let second: &[Call<'_>] = &[
            ("CreateMsgPortPPC", &[]),
            ("SetReplyPortPPC", &[Is(COPY), at(OTHERS)]),
            ("SetReplyPortPPC", &[Is(COPY), at(OTHERS)]),
            // The first has found its port.
            (UNTIL, &[Is(RESULTS + 4 * 5)]),
            ("PutPublicMsgPPC", &[Is(NAME), Is(COPY)]),
            ("WaitPortPPC", &[at(OTHERS)]),
            ("GetMsgPPC", &[at(OTHERS)]),
        ];
        let rt = finish(beside(first, &second_runs_ppc(), second, |mem| {
            write_c_string(mem, NAME, b"public");
            mem.write_u32(NAME + 0x10, NAME);
            mem.write_u32(COPY + MN_REPLYPORT, 0x1234);
        }));
        let [
            port,
            _,
            early,
            _,
            twice,
            found,
            waited,
            got,
            _,
            _,
            gone,
            again,
        ] = results(&rt);
        assert_eq!([early, twice, again], [NO_PORT, NO_PORT, YES]);
        assert_eq!([found, gone], [port, 0]);
        assert_eq!([waited, got], [COPY; 2]);
        let [reply_port, before, after, _, sent, waited, got] = others(&rt);
        assert_eq!([before, after, sent], [0x1234, reply_port, YES]);
        assert_eq!([waited, got], [COPY; 2]);
        assert_eq!(rt.memory().read_u8(COPY + LN_TYPE), NT_REPLYMSG);
        assert_eq!(rt.memory().read_u8(port + LN_TYPE), NT_MSGPORTPPC);
    }

    #[test]
    fn a_message_there_already_is_got_without_a_wait() {
        let list: &[Call<'_>] = &[
            ("CreateMsgPortPPC", &[]),
            ("PutMsgPPC", &[Of(0), Is(COPY)]),
            // It stays there when the port is made public.
            ("AddPortPPC", &[Of(0)]),
            ("WaitPortPPC", &[Of(0)]),
            // The signal is still there, and no message for it.
            ("SetSignalPPC", &[Is(0), Is(0)]),
            ("GetMsgPPC", &[Of(0)]),
            ("ReplyMsgPPC", &[Of(5)]),
            ("DeleteMsgPortPPC", &[Is(0)]),
        ];
        let mut rt = program(&calls(list), |_| {});
        run(&mut rt);
        let [port, _, _, waited, pending, got] = results(&rt);
        assert_eq!([waited, got], [COPY; 2]);
        assert_eq!(pending, 1 << rt.memory().read_u8(port + MP_SIGBIT));
        assert_eq!(rt.memory().read_u8(COPY + LN_TYPE), NT_FREEMSG);
    }

    /// "Freed either by another PPC task … or by a 68K task".
    #[test]
    fn either_side_frees_the_others_messages() {
        let first: &[Call<'_>] = &[
            ("AllocXMsgPPC", &[Is(100), Is(0)]),
            (UNTIL, &[Is(MESSAGE)]),
            ("FreeXMsgPPC", &[Of(1)]),
            ("FreeXMsgPPC", &[Is(0)]),
            ("AllocXMsgPPC", &[Is(65535 - BODY), Is(0)]),
            ("FreeXMsgPPC", &[Of(4)]),
            ("AllocXMsgPPC", &[Is(65536 - BODY), Is(0)]),
            ("AllocXMsgPPC", &[Is(u32::MAX), Is(0)]),
        ];
        let second = [
            set_d(0, 8).to_vec(),
            set_a(0, 0).to_vec(),
            powerpc(-72),
            d0_to(MESSAGE),
            until(RESULTS),
            a_from(0, RESULTS),
            powerpc(-78), // FreeXMsg
            vec![RTS],
        ]
        .concat();
        let mut rt = finish(beside(first, &second, &[], |_| {}));
        let [mine, others, _, _, largest, _, too_large, huge] = results(&rt);
        assert!(mine != 0 && others != 0 && largest != 0);
        assert_eq!([too_large, huge], [0, 0]);
        for message in [mine, others, largest] {
            assert_eq!(rt.heap_mut().size_of_live_alloc(message), None);
        }
    }

    /// One under way is there for its receiver when the sender has ended.
    #[test]
    fn a_message_outlives_its_sender() {
        let first: &[Call<'_>] = &[
            ("CreateMsgPortPPC", &[]),
            ("WaitPortPPC", &[Of(0)]),
            // The end of the second one frees its memory.
            (UNTIL, &[Is(OTHERS + 8)]),
            ("WaitTime", &[Is(0), Is(20_000)]),
            ("GetMsgPPC", &[Of(0)]),
            ("FreeXMsgPPC", &[Of(4)]),
        ];
        let second: &[Call<'_>] = &[
            ("AllocXMsgPPC", &[Is(8), Is(0)]),
            (UNTIL, &[Is(RESULTS)]),
            ("PutXMsgPPC", &[at(RESULTS), at(OTHERS)]),
        ];
        let rt = finish(beside(first, &second_runs_ppc(), second, |_| {}));
        assert_eq!(results::<5>(&rt)[4], others::<1>(&rt)[0]);
    }

    #[test]
    fn what_cannot_be_right_stops_the_program() {
        let bad = Is(COPY);
        let cases: [(&[Call<'_>], &str); 5] = [
            (
                &[("CreateMsgPortPPC", &[]), ("WaitPortPPC", &[Of(0)])],
                "would deadlock",
            ),
            (&[("WaitPortPPC", &[bad])], "has no signal"),
            (&[("DeleteMsgPortPPC", &[bad])], "not a live port"),
            (&[("FreeXMsgPPC", &[bad])], "not a live message"),
            (
                &[
                    ("AllocXMsgPPC", &[Is(8), Is(0)]),
                    ("FreeXMsgPPC", &[Of(0)]),
                    ("FreeXMsgPPC", &[Of(0)]),
                ],
                "not a live message",
            ),
        ];
        for (list, expected) in cases {
            let mut rt = program(&calls(list), |mem| {
                // An empty port, whose signal is none.
                init_list_header(mem, COPY + MP_MSGLIST);
            });
            let error = error(&mut rt);
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(error.contains(list[list.len() - 1].0), "{error}");
        }
    }

    #[test]
    fn without_a_free_signal_there_is_no_port() {
        let mut list: Vec<Call<'_>> = vec![("AllocSignalPPC", &[Is(u32::MAX)]); 16];
        list.push(("CreateMsgPortPPC", &[]));
        let mut rt = program(&calls(&list), |_| {});
        run(&mut rt);
        let [.., last, port] = results::<17>(&rt);
        assert_ne!(last, u32::MAX);
        assert_eq!(port, 0);
    }
}
