//! `input.device`, as far as a runtime without input has one.
//!
//! It opens, because the ROM's filesystem opens it (`FastFileSystem`, version
//! 40.1 of Kickstart 3.1, issue #115) and gives up if it can't. All that wants of
//! it is `IND_WRITEEVENT`, with an `IECLASS_DISKINSERTED` or
//! `IECLASS_DISKREMOVED` event for Workbench each time a volume comes or goes
//! (from its disassembly). Nothing here takes input events, so the command
//! succeeds and the event goes nowhere, as on a machine where no input handler
//! wants it.
//!
//! Every other command is `IOERR_NOCMD`. `IND_ADDHANDLER` above all: a handler
//! that is accepted and never called would have its program wait for ever, and
//! this way it is told.
//!
//! `PeekQualifier()` (LVO -42) says that no qualifier key is held.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext, INPUT_DEVICE_BASE, LibraryTable};
use crate::execio::{
    BeginIo, DeviceDriver, DeviceRegistry, IO_COMMAND_OFFSET, IO_DEVICE_OFFSET, IO_ERROR_OFFSET,
    IO_UNIT_OFFSET, IOERR_NOCMD, IoCall,
};
use crate::memory::AddressSpace;

const NAME: &str = "input.device";

/// `IND_WRITEEVENT` (`CMD_NONSTD` + 2, NDK `devices/input.h`).
const IND_WRITEEVENT: u16 = 11;

/// `_LVOPeekQualifier` (NDK `input_lib.i`).
const LVO_PEEK_QUALIFIER: i32 = -42;

/// The device ignores the unit and the flags (NDK `input.doc`, `OpenDevice`).
fn input_open<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    _unit: u32,
    _flags: u32,
) -> Result<i8, DispatchError> {
    ctx.mem
        .write_u32(ioreq + IO_DEVICE_OFFSET, INPUT_DEVICE_BASE);
    ctx.mem.write_u32(ioreq + IO_UNIT_OFFSET, 0);
    Ok(0)
}

fn input_close<C: Cpu>(_ctx: &mut HandlerContext<'_, C>, _ioreq: u32) -> Result<(), DispatchError> {
    Ok(())
}

fn input_begin_io<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    _call: IoCall,
) -> Result<BeginIo, DispatchError> {
    let error = match ctx.mem.read_u16(ioreq + IO_COMMAND_OFFSET) {
        IND_WRITEEVENT => 0,
        _ => IOERR_NOCMD,
    };
    ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, error as u8);
    Ok(BeginIo::Done)
}

/// No request is ever in progress.
fn input_abort_io<C: Cpu>(
    _ctx: &mut HandlerContext<'_, C>,
    _ioreq: u32,
) -> Result<u32, DispatchError> {
    Ok(0)
}

fn peek_qualifier_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// Registers the device on [`INPUT_DEVICE_BASE`].
pub(crate) fn register_input_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
    devices: &mut DeviceRegistry<C>,
) {
    crate::execio::register_device(
        table,
        mem,
        devices,
        DeviceDriver {
            name: NAME,
            base: INPUT_DEVICE_BASE,
            open: input_open::<C>,
            close: input_close::<C>,
            begin_io: input_begin_io::<C>,
            abort_io: input_abort_io::<C>,
            wait_io: crate::execio::wait_for_reply::<C>,
        },
    );
    table.register(
        mem,
        INPUT_DEVICE_BASE,
        LVO_PEEK_QUALIFIER,
        NAME,
        "PeekQualifier",
        peek_qualifier_handler::<C>,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{EXEC_LIBRARY_BASE, Runtime, StartConfig};
    use crate::memory::FlatMemory;

    const NAME: u32 = 0x1_8000;
    const IOREQ: u32 = 0x1_8100;

    /// What a program gets that opens unit 0, does the `calls` with `IOREQ` in
    /// `A1` and the library `base` in `A6`, or the device if that is 0, and
    /// exits with `D0`.
    fn run(command: u16, calls: &[(u32, i16)]) -> (i32, Runtime<M68kCpu>) {
        let mut words: Vec<u16> = Vec::new();
        // move.l #imm32,An
        let move_a = |words: &mut Vec<u16>, n: u16, imm: u32| {
            words.extend([0x207C | (n << 9), (imm >> 16) as u16, imm as u16]);
        };
        move_a(&mut words, 6, EXEC_LIBRARY_BASE);
        move_a(&mut words, 0, NAME);
        move_a(&mut words, 1, IOREQ);
        words.extend([0x7000, 0x7200]); // moveq #0,d0; moveq #0,d1
        words.extend([0x4EAE, -444i16 as u16]); // jsr OpenDevice(a6)
        for &(base, lvo) in calls {
            if base == 0 {
                let io_device = IOREQ + IO_DEVICE_OFFSET;
                // movea.l io_Device,a6
                words.extend([0x2C79, (io_device >> 16) as u16, io_device as u16]);
            } else {
                move_a(&mut words, 6, base);
            }
            move_a(&mut words, 1, IOREQ);
            words.extend([0x4EAE, lvo as u16]);
        }
        words.push(0x4E75); // rts

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        for (i, &word) in words.iter().enumerate() {
            mem.write_u16(entry + 2 * i as u32, word);
        }
        crate::guestmem::write_c_string(&mut mem, NAME, NAME_BYTES);
        mem.write_u16(IOREQ + IO_COMMAND_OFFSET, command);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                ..StartConfig::default()
            },
        );
        let code = rt.run(&mut Vec::new(), None).unwrap();
        (code, rt)
    }

    const NAME_BYTES: &[u8] = b"input.device";
    const DO_IO: (u32, i16) = (EXEC_LIBRARY_BASE, -456);

    #[test]
    fn it_opens_and_no_qualifier_key_is_held() {
        let (code, rt) = run(0, &[]);
        assert_eq!(code, 0);
        let device = rt.memory().read_u32(IOREQ + IO_DEVICE_OFFSET);
        assert_eq!(device, INPUT_DEVICE_BASE);
        // D0 was not 0 before: DoIO gave IOERR_NOCMD.
        let (qualifier, _) = run(0, &[DO_IO, (0, LVO_PEEK_QUALIFIER as i16)]);
        assert_eq!(qualifier, 0);
    }

    #[test]
    fn an_event_is_accepted_and_an_input_handler_is_not() {
        assert_eq!(run(IND_WRITEEVENT, &[DO_IO]).0, 0);
        // IND_ADDHANDLER, IND_SETTHRESH and CMD_READ.
        for command in [9, 13, 2] {
            let (code, rt) = run(command, &[DO_IO]);
            assert_eq!(code, i32::from(IOERR_NOCMD), "command {command}");
            let error = rt.memory().read_u8(IOREQ + IO_ERROR_OFFSET) as i8;
            assert_eq!(error, IOERR_NOCMD);
        }
    }
}
