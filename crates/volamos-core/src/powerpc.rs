//! `powerpc.library`, the WarpOS API for running PowerPC code from 68k
//! programs (issue #709): the library itself and the 68k-side calls that need
//! no PowerPC. `RunPPC`, and all that PowerPC code calls, is
//! [`crate::ppcrun`].
//!
//! # Opt-in
//!
//! Without [`Runtime::enable_powerpc`](crate::dispatch::Runtime::enable_powerpc)
//! (`--ppc`), `OpenLibrary("powerpc.library")` fails, as on an Amiga with no
//! PowerPC. It has to: a program with both kinds of code takes its 68k one
//! when the library won't open, and that works.
//!
//! # Ground truth
//!
//! The contract is Haage & Partner's own: `powerpc.doc`, `powerpc/powerpc.h`
//! and `powerpc_lib.fd` from the WarpUP 5.1 developer files (Aminet
//! `misc/os/WarpUP_V51Upd`). What another implementation answers where that
//! leaves a choice, the version and the CPU, is a [`Personality`]: PiStorm's
//! library (Emu68) or WarpOS on a real card. Nothing outside it may hold a
//! value specific to one of them.
//!
//! # Where the library lives
//!
//! In a block of the guest heap, unlike the libraries in the reserved
//! jump-table region ([`crate::backend::TRAP_TABLE_SIZE`]): its table reaches
//! down to -864, there is no room for that there, and only `--ppc` runs need
//! it. The functions for PowerPC code start at -300. A 68k `jsr` to one, or to
//! a call not implemented, traps as an unknown call and is named.

//!
//! # `warp.library`
//!
//! WarpOS's own hardware layer, which "is not documented because applications
//! should always use the powerpc.library" (`WarpOS_english.guide`). Some look
//! for it all the same, to see that WarpOS is there: the WarpDT datatypes open
//! it, and give up without it. So PiStorm's library
//! (`github.com/michalsc/powerpc.library`, commit `8785afb`) and the ones for
//! Sonnet cards each add one that can only be opened and closed, and so does
//! `--ppc`. A call to one of its functions stops the program with an error;
//! PiStorm's return 0.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{
    DOS_LIBRARY_BASE, DispatchError, EXEC_LIBRARY_BASE, HandlerContext, LibraryTable,
};
use crate::execfmt::render_format;
use crate::execmem::{alloc_aligned_block, free_aligned_block, set_cache_control};
use crate::guestmem::read_c_string;
use crate::lvos::powerpc::POWERPC_LVOS;
use crate::memory::AddressSpace;
use crate::ppcrun::functions::messages;

/// The library's name, for `OpenLibrary` and diagnostics.
pub const POWERPC_LIBRARY: &str = "powerpc.library";

/// See the module doc.
pub const WARP_LIBRARY: &str = "warp.library";
/// `lib_Version` and `lib_Revision` of it: WarpUP 5.1's (its id string is
/// `WARP 5.1 (7.2.2001)`) and PiStorm's.
pub(crate) const WARP_VERSION: (u16, u16) = (5, 1);
/// Its deepest vector's distance from its base.
pub(crate) const WARP_JUMP_TABLE_SIZE: u16 = 414;

/// `CPUF_604E` (`powerpc/powerpc.h`).
const CPUF_604E: u32 = 1 << 16;
/// `CPUF_G3` (`powerpc/powerpc.h`).
const CPUF_G3: u32 = 1 << 21;
/// `CPUF_EMU68`, Emu68's addition to the `CPUF_` bits.
const CPUF_EMU68: u32 = 1 << 28;

/// The rate of the PowerPC's clock under `--clock-mhz`, unless
/// `--ppc-clock-mhz` has another: 400 MHz, as fast as the first 750s got, and
/// four times the bus clock that `GetInfo` reports.
pub const DEFAULT_CLOCK_HZ: f64 = 400_000_000.0;

/// Which implementation of `powerpc.library` this one presents itself as.
///
/// The one place for a value that differs between them. The Emu68 ones are
/// from its source before its first release
/// (`github.com/michalsc/powerpc.library`, commit `e2cd20b`, where the version
/// went from 17.15 to 20.1 with the same functions), so they may have to follow
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Personality {
    /// `lib_Version`.
    pub version: u16,
    /// `lib_Revision`.
    pub revision: u16,
    /// What `GetCPU` returns.
    pub cpu: u32,
    /// The processor version register, which `mfpvr` reads.
    pub pvr: u32,
}

impl Personality {
    /// PiStorm's library, for Emu68's PowerPC emulation: a G3, with Emu68's
    /// own bit beside the "one specific bit" the autodoc promises.
    pub const EMU68: Self = Self {
        version: 20,
        revision: 1,
        cpu: CPUF_EMU68 | CPUF_G3,
        // Emu68's own version number, in the half that says which processor.
        pvr: 0xEE68_0000,
    };

    /// Haage & Partner's last release (WarpUP 5.1) on a 604e card.
    pub const WARPOS: Self = Self {
        version: 16,
        revision: 1,
        cpu: CPUF_604E,
        // The 604e's, with no revision.
        pvr: 0x0009_0000,
    };
}

/// Bytes from the start of the library's block to its base: the jump table
/// down to `IsExceptionMode` (-864), rounded up to keep the base aligned.
pub(crate) const NEGATIVE_SIZE: u32 = 896;

/// The deepest vector's distance from the base, for `lib_NegSize`.
pub(crate) const JUMP_TABLE_SIZE: u16 = 864;

/// `sizeof(struct PPCBase)` (`powerpc/powerpc.h`): `struct Library` (34),
/// four pointers and two bytes.
pub(crate) const PPCBASE_SIZE: u32 = 52;

/// Alignment of the base: a PowerPC cache line, twice over. Emu68's is the
/// same.
pub(crate) const BASE_ALIGN: u32 = 64;

/// `PPCBase.PPC_SysLib`: exec's base.
const PPC_SYSLIB_OFFSET: u32 = 34;
/// `PPCBase.PPC_DosLib`: `dos.library`'s base.
const PPC_DOSLIB_OFFSET: u32 = 38;

/// Fills the fields of `struct PPCBase` after its `struct Library`.
/// `PPC_SegList`, `PPC_NearBase`, `PPC_Flags` and `PPC_DosVer` are the real
/// library's own business and stay zero.
pub(crate) fn write_ppcbase_fields(mem: &mut dyn AddressSpace, base: u32) {
    mem.write_u32(base + PPC_SYSLIB_OFFSET, EXEC_LIBRARY_BASE);
    mem.write_u32(base + PPC_DOSLIB_OFFSET, DOS_LIBRARY_BASE);
}

/// `GetCPU` (LVO -42). `D0` = the `CPUF_` bits of [`Personality::cpu`].
fn get_cpu_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>, cpu: u32) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), cpu);
    Ok(())
}

/// `PowerDebugMode` (LVO -48: `D0` = level 0-3). Sets how much the library
/// reports about itself on the serial port, "to improve the maintenance of
/// this library" (autodoc). This one has nothing of the kind to report.
fn power_debug_mode_handler<C: Cpu>(_: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

/// Alignment of an `AllocVec32` block, a PowerPC cache line: "The minimal
/// alignment of the memory block is 32" (autodoc).
const ALLOCVEC32_ALIGN: u32 = 32;

/// `AllocVec32` (LVO -54: `D0` = size, `D1` = `MEMF_` attributes). `D0` = the
/// block, or 0.
///
/// The real one takes a larger `AllocVec` block and aligns an address in it.
/// This one asks the heap for an aligned block, so `--sanitize` knows its
/// true edges. A size of 0 gets a small block, as the larger one does there.
fn alloc_vec32_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let size = ctx.cpu.data_register(DataRegister(0));
    let attributes = ctx.cpu.data_register(DataRegister(1));
    let block = alloc_aligned_block(ctx, size, attributes, ALLOCVEC32_ALIGN).unwrap_or(0);
    ctx.cpu.set_data_register(DataRegister(0), block);
    Ok(())
}

/// `FreeVec32` (LVO -60: `A1` = a block from `AllocVec32`). `NULL` is ignored
/// as `FreeVec` ignores it, which the autodoc does not promise. Anything else
/// that is not a live block stops the program, as in exec's `FreeVec`.
fn free_vec32_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let block = ctx.cpu.address_register(AddressRegister(1));
    ctx.ppc.forget_block(block);
    if block == 0 || free_aligned_block(ctx, block) {
        return Ok(());
    }
    Err(DispatchError::HandlerFailed {
        library: POWERPC_LIBRARY.to_string(),
        lvo: -60,
        handler_name: "FreeVec32".to_string(),
        message: format!(
            "{block:#010x} is not a live AllocVec32 block (never allocated, or already freed)"
        ),
    })
}

/// `SPrintF68K` (LVO -66: `A0` = format, `A1` = its values). Prints "to the
/// serial port using the AMIGA-OS functions `exec/RawPutChar` and
/// `exec/RawDoFmt`" (autodoc), so to stderr, where this runtime's
/// `RawPutChar` goes. That skips the NUL `RawDoFmt` ends with, as here.
fn sprintf_68k_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    use std::io::Write as _;
    let format = ctx.cpu.address_register(AddressRegister(0));
    let values = ctx.cpu.address_register(AddressRegister(1));
    let _ = std::io::stderr().write_all(&serial_text(ctx.mem, format, values));
    Ok(())
}

/// What `SPrintF68K` and `SPrintF` print.
pub(crate) fn serial_text(mem: &dyn AddressSpace, format: u32, values: u32) -> Vec<u8> {
    let format = read_c_string(mem, format);
    let (mut text, _) = render_format(mem, &format, values);
    text.retain(|&byte| byte != 0);
    text
}

/// `PPCSTATEF_POWERSAVE` (`powerpc/powerpc.h`): the PowerPC is idle.
const PPCSTATEF_POWERSAVE: u32 = 1 << 0;
/// `PPCSTATEF_APPACTIVE`: "PPC application tasks are currently active resp.
/// installed in the system".
const PPCSTATEF_APPACTIVE: u32 = 1 << 1;
/// `PPCSTATEF_APPRUNNING`: one of them "is ready or running".
const PPCSTATEF_APPRUNNING: u32 = 1 << 2;

/// `GetPPCState` (LVO -90). `D0` = `PPCSTATEF_` bits. A process keeps its
/// PowerPC side after its first `RunPPC`.
fn get_ppc_state_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let mut state = 0;
    if ctx.ppc.any_task() {
        state |= PPCSTATEF_APPACTIVE;
    }
    state |= if ctx.ppc.any_running(ctx.tasks) {
        PPCSTATEF_APPRUNNING
    } else {
        PPCSTATEF_POWERSAVE
    };
    ctx.cpu.set_data_register(DataRegister(0), state);
    Ok(())
}

/// `SetCache68K`'s `cacheflags` (`powerpc/powerpc.h`). The header also
/// numbers lock and unlock calls (3, 4, 8 and 9), which are for the PowerPC's
/// `SetCache`: the autodoc lists none of them here, and they do nothing.
mod cache {
    pub const DCACHE_OFF: u32 = 1;
    pub const DCACHE_ON: u32 = 2;
    pub const DCACHE_FLUSH: u32 = 5;
    pub const ICACHE_OFF: u32 = 6;
    pub const ICACHE_ON: u32 = 7;
    pub const ICACHE_INVALIDATE: u32 = 10;
    pub const DCACHE_INVALIDATE: u32 = 11;
}

/// `CACRF_EnableI` (`exec/execbase.h`).
const CACRF_ENABLE_I: u32 = 1 << 0;
/// `CACRF_EnableD` (`exec/execbase.h`).
const CACRF_ENABLE_D: u32 = 1 << 8;

/// `SetCache68K` (LVO -96: `D0` = action, `A0` = start, `D1` = length). The
/// 68k's caches, through the state exec's `CacheControl` and `CacheClearE`
/// use. The range is ignored, as in this runtime's `CacheClearE`.
fn set_cache_68k_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    match ctx.cpu.data_register(DataRegister(0)) {
        cache::DCACHE_OFF => {
            // "The Cache is flushed automatically."
            ctx.mem.invalidate_dcache();
            set_cache_control(ctx, 0, CACRF_ENABLE_D);
        }
        cache::DCACHE_ON => {
            set_cache_control(ctx, CACRF_ENABLE_D, CACRF_ENABLE_D);
        }
        cache::ICACHE_OFF => {
            set_cache_control(ctx, 0, CACRF_ENABLE_I);
        }
        cache::ICACHE_ON => {
            set_cache_control(ctx, CACRF_ENABLE_I, CACRF_ENABLE_I);
        }
        cache::DCACHE_FLUSH | cache::DCACHE_INVALIDATE => ctx.mem.invalidate_dcache(),
        cache::ICACHE_INVALIDATE => ctx.mem.invalidate_icache(),
        _ => {}
    }
    Ok(())
}

/// Registers the 68k-side handlers on the library at `base`.
pub(crate) fn register_powerpc_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
    base: u32,
    personality: Personality,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(mem, base, POWERPC_LVOS, POWERPC_LIBRARY, $name, $handler)
                .unwrap_or_else(|e| panic!("{} should be in POWERPC_LVOS: {e}", $name));
        };
    }
    reg!("RunPPC", crate::ppcrun::run_ppc_handler::<C>);
    reg!("WaitForPPC", crate::ppcrun::wait_for_ppc_handler::<C>);
    reg!("GetCPU", move |ctx: &mut HandlerContext<'_, C>| {
        get_cpu_handler(ctx, personality.cpu)
    });
    reg!("PowerDebugMode", power_debug_mode_handler::<C>);
    reg!("AllocVec32", alloc_vec32_handler::<C>);
    reg!("FreeVec32", free_vec32_handler::<C>);
    reg!("SPrintF68K", sprintf_68k_handler::<C>);
    reg!("AllocXMsg", messages::alloc_xmsg_68k::<C>);
    reg!("FreeXMsg", messages::free_xmsg_68k::<C>);
    reg!("PutXMsg", messages::put_xmsg_68k::<C>);
    reg!(
        "CreatePPCTask",
        crate::ppcrun::tasks::create_ppc_task_handler::<C>
    );
    reg!("GetPPCState", get_ppc_state_handler::<C>);
    reg!("SetCache68K", set_cache_68k_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{CpuType, M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{CACHE_BITS_ADDR, Runtime, RuntimeError, StartConfig};
    use crate::memory::FlatMemory;

    const RTS: u16 = 0x4E75;

    /// `move.l #value,dN`.
    fn set_d(n: u16, value: u32) -> [u16; 3] {
        [0x203C | (n << 9), (value >> 16) as u16, value as u16]
    }

    /// `movea.l #value,aN`.
    fn set_a(n: u16, value: u32) -> [u16; 3] {
        [0x207C | (n << 9), (value >> 16) as u16, value as u16]
    }

    /// `jsr lvo(a6)`.
    fn call(lvo: i32) -> [u16; 2] {
        [0x4EAE, lvo as u16]
    }

    /// A program that opens the library with exec's `OpenLibrary`, leaves its
    /// base in `A6` and runs `words`. If it doesn't open, the result is 0.
    fn program(personality: Personality, version: u16, words: &[u16]) -> Runtime<M68kCpu> {
        let mut full = Vec::new();
        full.extend([0x2C78, 4]); // movea.l 4.w,a6
        full.extend([0x43FA, 18]); // lea name(pc),a1
        full.push(0x7000 | version); // moveq #version,d0
        full.extend(call(-552)); // OpenLibrary
        full.push(0x4A80); // tst.l d0
        full.push(0x6602); // bne.s over the rts
        full.push(RTS);
        full.extend([0x6000, 18]); // bra.w over the name
        for pair in b"powerpc.library\0".chunks(2) {
            full.push(u16::from_be_bytes([pair[0], pair[1]]));
        }
        full.push(0x2C40); // movea.l d0,a6
        full.extend(words);

        let mut mem = FlatMemory::new(0x2_0000);
        for (i, word) in full.iter().enumerate() {
            mem.write_u16(TRAP_TABLE_END + 2 * i as u32, *word);
        }
        let mut rt = Runtime::new(
            M68kCpu::with_config(CpuType::M68040, false),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.enable_powerpc(personality).unwrap();
        rt
    }

    fn run(rt: &mut Runtime<M68kCpu>) -> u32 {
        rt.run(&mut Vec::new(), None).expect("run should succeed") as u32
    }

    #[test]
    fn opens_up_to_its_own_version_with_a_complete_base() {
        let base_in_d0 = [0x200E, RTS]; // move.l a6,d0
        for (personality, version) in [(Personality::EMU68, 20), (Personality::WARPOS, 16)] {
            assert_eq!(
                run(&mut program(personality, version + 1, &base_in_d0)),
                0,
                "a newer version than there is"
            );
            let mut rt = program(personality, version, &base_in_d0);
            let base = run(&mut rt);
            assert_ne!(base, 0);
            assert_eq!(base % BASE_ALIGN, 0);
            let mem = rt.memory();
            assert_eq!(mem.read_u16(base + 16), 864, "lib_NegSize");
            assert_eq!(mem.read_u16(base + 20), version);
            assert_eq!(mem.read_u16(base + 22), personality.revision);
            let id = read_c_string(mem, mem.read_u32(base + 24));
            let expected = format!("powerpc.library {version}.{} ", personality.revision);
            assert!(id.starts_with(expected.as_bytes()), "{id:?}");
            assert_eq!(mem.read_u32(base + PPC_SYSLIB_OFFSET), EXEC_LIBRARY_BASE);
            assert_eq!(mem.read_u32(base + PPC_DOSLIB_OFFSET), DOS_LIBRARY_BASE);
        }
    }

    #[test]
    fn get_cpu_answers_for_the_personality() {
        for (personality, cpu) in [
            (Personality::EMU68, 0x1020_0000),
            (Personality::WARPOS, 0x0001_0000),
        ] {
            let mut words = call(-42).to_vec();
            words.push(RTS);
            assert_eq!(run(&mut program(personality, 15, &words)), cpu);
        }
    }

    #[test]
    fn alloc_vec32_blocks_are_aligned_cleared_and_freed() {
        const MEMF_CLEAR: u32 = 1 << 16;
        let mut words = Vec::new();
        // An odd-sized block first, so that alignment is not luck.
        for size in [12, 100] {
            words.extend(set_d(0, size));
            words.extend(set_d(1, MEMF_CLEAR));
            words.extend(call(-54));
        }
        words.push(RTS);
        let mut rt = program(Personality::EMU68, 15, &words);
        rt.enable_dirty_heap();
        let block = run(&mut rt);
        assert_ne!(block, 0);
        assert_eq!(block % 32, 0);
        assert!((0..100).all(|i| rt.memory().read_u8(block + i) == 0));

        let mut words = Vec::new();
        words.extend(set_d(0, 100));
        words.extend(set_d(1, 0));
        words.extend(call(-54));
        words.push(0x2240); // movea.l d0,a1
        words.extend(call(-60));
        words.push(RTS);
        let mut rt = program(Personality::EMU68, 15, &words);
        let before = rt.heap_mut().live_alloc_count();
        run(&mut rt);
        assert_eq!(rt.heap_mut().live_alloc_count(), before);
    }

    #[test]
    fn alloc_vec32_fails_with_null_when_there_is_no_room() {
        for size in [0x10_0000, u32::MAX] {
            let mut words = set_d(0, size).to_vec();
            words.extend(set_d(1, 0));
            words.extend(call(-54));
            words.push(RTS);
            assert_eq!(run(&mut program(Personality::EMU68, 15, &words)), 0);
        }
    }

    #[test]
    fn free_vec32_ignores_null_and_refuses_what_is_not_a_block() {
        let mut words = set_a(1, 0).to_vec();
        words.extend(call(-60));
        words.extend([0x7007, RTS]); // moveq #7,d0
        assert_eq!(run(&mut program(Personality::EMU68, 15, &words)), 7);

        let mut words = set_a(1, 0x1_8004).to_vec();
        words.extend(call(-60));
        words.push(RTS);
        let err = program(Personality::EMU68, 15, &words)
            .run(&mut Vec::new(), None)
            .unwrap_err();
        assert!(err.to_string().contains("FreeVec32"), "{err}");
    }

    #[test]
    fn set_cache_68k_switches_the_68k_caches_exec_reports() {
        let after = |actions: &[u32]| {
            let mut words = Vec::new();
            for &action in actions {
                words.extend(set_d(0, action));
                words.extend(set_d(1, 0));
                words.extend(set_a(0, 0));
                words.extend(call(-96));
            }
            words.push(RTS);
            let mut rt = program(Personality::EMU68, 15, &words);
            run(&mut rt);
            rt.memory().read_u32(CACHE_BITS_ADDR) & (CACRF_ENABLE_I | CACRF_ENABLE_D)
        };
        assert_eq!(after(&[2, 7]), CACRF_ENABLE_I | CACRF_ENABLE_D);
        assert_eq!(after(&[2, 7, 1]), CACRF_ENABLE_I);
        assert_eq!(after(&[2, 7, 6]), CACRF_ENABLE_D);
        assert_eq!(
            after(&[2, 7, 5, 10, 11, 3, 99]),
            CACRF_ENABLE_I | CACRF_ENABLE_D
        );
    }

    #[test]
    fn the_library_has_a_checksum_sum_library_accepts() {
        let mut rt = program(Personality::EMU68, 15, &[0x200E, RTS]); // move.l a6,d0
        let base = run(&mut rt);
        assert!(crate::execlib::sum_library_impl(rt.memory_mut(), base));
        // Not because it was only now computed (LIBF_CHANGED).
        rt.memory_mut().write_u16(base - 28, 0x1234);
        assert!(!crate::execlib::sum_library_impl(rt.memory_mut(), base));
    }

    #[test]
    fn a_ppc_side_function_called_from_68k_code_is_named() {
        let mut words = call(-300).to_vec();
        words.push(RTS);
        let err = program(Personality::EMU68, 15, &words)
            .run(&mut Vec::new(), None)
            .unwrap_err();
        assert!(matches!(
            err,
            RuntimeError::Dispatch(DispatchError::UnknownCall { .. })
        ));
        assert!(err.to_string().contains("powerpc.library/Run68K"), "{err}");
    }

    /// Opens `warp.library` with `version` and runs `words` with it in `a6`.
    fn with_warp_library(version: u16, words: &[u16]) -> Runtime<M68kCpu> {
        let name = 0x1_8000;
        let mut full = vec![0x2C78, 4]; // movea.l 4.w,a6
        full.extend(set_a(1, name));
        full.push(0x7000 | version); // moveq #version,d0
        full.extend(call(-552)); // OpenLibrary
        full.push(0x2C40); // movea.l d0,a6
        full.extend(words);
        let mut rt = program(Personality::EMU68, 15, &full);
        crate::guestmem::write_c_string(rt.memory_mut(), name, WARP_LIBRARY.as_bytes());
        rt
    }

    #[test]
    fn warp_library_opens_as_version_5_1() {
        let mut rt = with_warp_library(5, &[0x200E, RTS]); // move.l a6,d0
        let base = run(&mut rt);
        assert_ne!(base, 0);
        assert_eq!(rt.memory().read_u32(base + 20), 5 << 16 | 1);
        let id = read_c_string(rt.memory(), rt.memory().read_u32(base + 24));
        assert_eq!(id, b"warp.library 5.1 (volamos)\r\n");
        assert!(crate::execlib::sum_library_impl(rt.memory_mut(), base));

        assert_eq!(run(&mut with_warp_library(6, &[0x200E, RTS])), 0);
    }

    #[test]
    fn a_call_of_warp_library_is_an_error_that_names_it() {
        for lvo in [-30, -414] {
            let words = [&call(lvo)[..], &[RTS]].concat();
            let err = with_warp_library(5, &words)
                .run(&mut Vec::new(), None)
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("warp.library({lvo})")), "{err}");
        }
    }

    /// As exec finds a library in its list, whatever file there is.
    #[test]
    fn both_libraries_open_by_a_path_too() {
        for name in [&b"LIBS:warp.library"[..], b"LIBS:powerpc.library"] {
            let mut rt = with_warp_library(5, &[0x200E, RTS]); // move.l a6,d0
            crate::guestmem::write_c_string(rt.memory_mut(), 0x1_8000, name);
            assert_ne!(run(&mut rt), 0, "{name:?}");
        }
    }
}
