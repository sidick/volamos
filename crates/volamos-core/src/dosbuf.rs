//! `dos.library` buffered I/O: `FGetC`/`FPutC`/`UnGetC`/`FRead`/
//! `FWrite`/`FGets`/`FPuts`/`WriteChars`/`Flush`/`SetVBuf`.
//!
//! # Scope: no real internal buffer
//!
//! Real AmigaOS gives every `FileHandle` a `SetVBuf`-configurable
//! internal buffer purely as a *performance* optimization (batching
//! small reads/writes into fewer handler round-trips) -- per the RKRM,
//! `SetVBuf`/buffer size/mode never change what bytes end up where, only
//! how many host-level I/O calls it takes to get them there. Since this
//! runtime's own [`crate::dosfile::DosState::read`]/[`crate::dosfile::
//! DosState::write`] already reach the host file immediately on every
//! call (there is no intermediate buffering layer to bypass or flush),
//! every function here is implemented directly on top of those, one
//! host call at a time, with **no behavioral difference** from a real,
//! buffered implementation as observed by a guest program -- the same
//! bytes go to and come from the same places in the same order. What does
//! show is `IoErr()`: a real read sets it when it fills the buffer, and not
//! otherwise. So [`Fill`] counts when that would be, by the size given to
//! `SetVBuf` (which always reports success). `Flush` starts that count again
//! and has nothing to write; it always reports `DOSTRUE`, as the real function is
//! documented to.
//!
//! # Blocking on a `PIPE:`
//!
//! A call that would have to wait on a [`crate::dospipe`] channel (an
//! empty pipe to read, a full one to write) blocks the task and is
//! re-entered from scratch when the pipe changes (issue #268), so each
//! handler here returns at once, touching nothing, when it is switched
//! away from. `FGets`/`FRead` consume bytes as they go, so what they
//! took is kept in [`crate::dosfile::DosState::stdio_progress`] and
//! only written to the guest's buffer when the call completes.
//!
//! The one piece of real, observable state this scope still requires is
//! what `UnGetC` pushed back (`DosState::ungetc_buf`), which all buffered
//! reads take before the host file, and the last bytes that were read
//! (`last_getc`), which say how often it can: it goes back over one each time.
//!
//! The other is the command line `RunCommand` stuffs into the buffer of
//! `Input()` (`crate::dosfile::DosState::input_buf`): buffered reads of
//! the current `Input()` return it before any host stdin, as they do on
//! AmigaOS, where `ReadArgs` reads its arguments that way.
//!
//! `SelectInput`/`SelectOutput` (redirecting a *process's* default
//! `Input()`/`Output()` handle) and other interactive-file-specific
//! behavior (`IsInteractive`) are out of scope.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::map_io_error;
use crate::guestmem::{addr_from_bptr, read_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;

/// `FGetC`/`FPutC`/`FPuts`/`FGets`/`UnGetC`'s "end of stream or error"
/// sentinel -- `dos/stdio.h`.
const ENDSTREAMCH: i32 = -1;

/// `Flush`'s always-`DOSTRUE` return value.
const DOSTRUE: u32 = 0xFFFF_FFFF;

/// The size of a handle's buffer, and the least `SetVBuf` can make it (measured on
/// Kickstart 3.1, `fixtures/buffills`).
const BUFFER_SIZE: u32 = 196;

/// `BUF_NONE` (`<dos/stdio.h>`).
const BUF_NONE: u32 = 2;

/// When reading from a handle fills its buffer, which it does not have here (see the
/// module docs).
pub(crate) struct Fill {
    size: u32,
    /// `SetVBuf` with `BUF_NONE`: each byte is read by itself.
    unbuffered: bool,
    /// How many more bytes come from it.
    left: u32,
    end: End,
    /// Whether it was read from since it was opened or flushed.
    reading: bool,
}

/// What a program had of its input when it started another.
pub(crate) struct ReadBuffer {
    addr: u32,
    pushed: Option<Vec<u8>>,
    history: Option<std::collections::VecDeque<u8>>,
    fill: Option<(u32, End)>,
}

/// Where a handle is as to the end of its file.
#[derive(PartialEq, Eq)]
enum End {
    No,
    /// The last read met it.
    Met,
    /// And that was put back: the next one says so again without a look at the file.
    PutBack,
}

impl Default for Fill {
    fn default() -> Self {
        Fill {
            size: BUFFER_SIZE,
            unbuffered: false,
            left: 0,
            end: End::No,
            reading: false,
        }
    }
}

/// What reading one byte came to.
pub(crate) enum Byte {
    /// A byte, or `None` at end of file.
    Got(Option<u8>),
    /// An `IoErr()` code.
    Failed(i32),
    /// The read blocked on an empty `PIPE:` and the task was switched
    /// away from; the handler must return at once.
    Switched,
}

/// One byte from `addr`: what was pushed back, then the command line, then the
/// handle itself, where an empty `PIPE:` blocks. Sets `IoErr()` if that would fill
/// the buffer, or fails. `call` names the caller in a deadlock error.
fn read_byte<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    call: &str,
) -> Result<Byte, DispatchError> {
    let byte = next_byte(ctx, addr, call)?;
    match byte {
        Byte::Got(Some(byte)) => {
            ctx.dos.remember_read(addr, byte);
        }
        // The buffer is empty now: there is nothing to go back to.
        Byte::Got(None) => {
            ctx.dos.last_getc.remove(&addr);
        }
        Byte::Failed(_) | Byte::Switched => {}
    }
    Ok(byte)
}

/// [`read_byte`], but `UnGetC` is not told.
pub(crate) fn next_byte<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    call: &str,
) -> Result<Byte, DispatchError> {
    ctx.dos.read_fills.entry(addr).or_default().reading = true;
    if let Some(pushed) = ctx.dos.ungetc_buf.get_mut(&addr).and_then(Vec::pop) {
        return Ok(Byte::Got(Some(pushed)));
    }
    if let Some(byte) = ctx.dos.buffered_input_byte(addr) {
        return Ok(Byte::Got(Some(byte)));
    }
    let fill = ctx.dos.read_fills.entry(addr).or_default();
    if fill.end == End::PutBack {
        fill.end = End::Met;
        return Ok(Byte::Got(None));
    }
    let byte = read_new_byte(ctx, addr, call)?;
    let fill = ctx.dos.read_fills.entry(addr).or_default();
    match byte {
        Byte::Got(Some(_)) => {
            fill.end = End::No;
            if fill.left == 0 {
                fill.left = if fill.unbuffered { 1 } else { fill.size };
                ctx.dos.set_io_err(0);
            }
            let fill = ctx.dos.read_fills.entry(addr).or_default();
            fill.left -= 1;
        }
        // A buffer that was not full is at its end, so this is a try to fill it.
        Byte::Got(None) => {
            fill.left = 0;
            fill.end = End::Met;
            ctx.dos.set_io_err(0);
        }
        Byte::Failed(code) => {
            fill.left = 0;
            ctx.dos.set_io_err(code);
        }
        Byte::Switched => {}
    }
    Ok(byte)
}

/// How many bytes `UnGetC` can go back over. Real ones are those still in the
/// handle's buffer.
const HISTORY: usize = 256;

impl crate::dosfile::DosState {
    /// Has `UnGetC` go back over `byte`, which was read from `addr`.
    pub(crate) fn remember_read(&mut self, addr: u32, byte: u8) {
        let history = self.last_getc.entry(addr).or_default();
        if history.len() == HISTORY {
            history.pop_front();
        }
        history.push_back(byte);
    }

    /// Whether [`Self::input_buf`] is in the buffer of `addr`, as far as `Flush` and
    /// `Seek` go. A console opened by name is the `Output()` handle here, where a
    /// real one is another: the arguments stay when that is flushed, since it may be
    /// for what was written.
    fn arguments_are_at(&self, addr: u32) -> bool {
        self.current_input_is(addr) && !self.is_stdout(addr)
    }

    /// Empties the buffer of the input for a program to be started with its arguments
    /// there, and gives what it was for [`Self::restore_read_buffer`].
    pub(crate) fn take_read_buffer(&mut self, addr: u32) -> ReadBuffer {
        ReadBuffer {
            addr,
            pushed: self.ungetc_buf.remove(&addr),
            history: self.last_getc.remove(&addr),
            fill: self.read_fills.get_mut(&addr).map(|fill| {
                let left = std::mem::take(&mut fill.left);
                (left, std::mem::replace(&mut fill.end, End::No))
            }),
        }
    }

    /// Whether it is being read from stays as it is: a real one doesn't keep that.
    /// Nothing is put back if the program closed the handle.
    pub(crate) fn restore_read_buffer(&mut self, was: ReadBuffer) {
        if was.fill.is_some() && !self.read_fills.contains_key(&was.addr) {
            return;
        }
        self.ungetc_buf.remove(&was.addr);
        self.last_getc.remove(&was.addr);
        if let Some(pushed) = was.pushed {
            self.ungetc_buf.insert(was.addr, pushed);
        }
        if let Some(history) = was.history {
            self.last_getc.insert(was.addr, history);
        }
        if let Some(fill) = self.read_fills.get_mut(&was.addr) {
            (fill.left, fill.end) = was.fill.unwrap_or((0, End::No));
        }
    }

    /// How many bytes the buffer of `addr` has that were not read, or were put back,
    /// with what is left of the arguments. `None` if there is nothing to go back over:
    /// it was not read from yet, or the last read met the end. That a caller of
    /// `RunCommand` read from it counts, so the command's first `Flush` goes back by
    /// all of its arguments then (measured on Kickstart 3.1, `fixtures/flushargs`).
    pub(crate) fn unread_bytes(&self, addr: u32) -> Option<usize> {
        let mut unread = self.ungetc_buf.get(&addr).map_or(0, Vec::len);
        let mut reading = unread != 0;
        if self.arguments_are_at(addr) {
            reading |= self.input_pos != 0;
            unread += self.input_buf.len().saturating_sub(self.input_pos);
        }
        let fill = self.read_fills.get(&addr);
        reading |= fill.is_some_and(|fill| fill.reading);
        let at_end = fill.is_some_and(|fill| fill.end != End::No);
        (reading && (unread != 0 || !at_end)).then_some(unread)
    }

    /// Has the next buffered read of `addr` start at the handle's own place: what
    /// was put back is gone, and the arguments if it is `Input()`.
    pub(crate) fn empty_read_buffer(&mut self, addr: u32) {
        if self.arguments_are_at(addr) {
            self.input_buf.clear();
            self.input_pos = 0;
        }
        self.ungetc_buf.remove(&addr);
        self.last_getc.remove(&addr);
        if let Some(fill) = self.read_fills.get_mut(&addr) {
            fill.left = 0;
            fill.end = End::No;
            fill.reading = false;
        }
    }

    /// Puts back the end of the file, if the last read of `addr` met it.
    pub(crate) fn unread_end(&mut self, addr: u32) -> bool {
        match self.read_fills.get_mut(&addr) {
            Some(fill) if fill.end != End::No => {
                fill.end = End::PutBack;
                true
            }
            _ => false,
        }
    }

    /// Puts back `bytes`, which were read from `addr` but not used.
    pub(crate) fn unread(&mut self, addr: u32, bytes: &[u8]) {
        let pushed = self.ungetc_buf.entry(addr).or_default();
        if pushed.is_empty() && !self.input_buf.is_empty() && self.current_input_is(addr) {
            // Where `ReadArgs` finds them too.
            self.push_back_input(bytes);
        } else {
            self.ungetc_buf
                .entry(addr)
                .or_default()
                .extend(bytes.iter().rev());
        }
    }
}

/// [`next_byte`] from the handle itself.
fn read_new_byte<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    call: &str,
) -> Result<Byte, DispatchError> {
    if ctx.dos.pipe_id(addr).is_none() && crate::dosguest::handler_port(ctx, addr).is_none() {
        return Ok(match ctx.dos.read(addr, 1) {
            Ok(bytes) => Byte::Got(bytes.first().copied()),
            Err(code) => Byte::Failed(code),
        });
    }
    Ok(
        match crate::dospipe::read(ctx, addr, 1, crate::dospipe::dos_lvo(call), call)? {
            crate::dospipe::Outcome::Done(Ok(bytes)) => Byte::Got(bytes.first().copied()),
            crate::dospipe::Outcome::Done(Err(code)) => Byte::Failed(code),
            crate::dospipe::Outcome::Switched => Byte::Switched,
        },
    )
}

/// What reading a line came to.
pub(crate) enum Line {
    /// The line, with its `\n` unless the stream ended first (empty at
    /// once at end of file, or on a read error).
    Got(Vec<u8>),
    /// The read blocked, on an empty `PIPE:` or a handler, and the task was
    /// switched away from: the handler must return at once. What was read of the
    /// line is kept for when the call runs again.
    Switched,
}

/// One line from `addr`, as `FGets` would read it (`call` names the caller in
/// a deadlock error).
pub(crate) fn read_line<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    call: &str,
) -> Result<Line, DispatchError> {
    // What an earlier, blocked attempt already took.
    let key = (ctx.current_task, addr);
    let mut line = ctx.dos.stdio_progress.remove(&key).unwrap_or_default();
    loop {
        match read_byte(ctx, addr, call)? {
            Byte::Got(Some(byte)) => {
                line.push(byte);
                if byte == b'\n' {
                    break;
                }
            }
            Byte::Got(None) | Byte::Failed(_) => break,
            Byte::Switched => {
                ctx.dos.stdio_progress.insert(key, line);
                return Ok(Line::Switched);
            }
        }
    }
    Ok(Line::Got(line))
}

/// Core of `FGetC`. `None`
/// means the read blocked and the task was switched away from: the
/// caller returns at once, and the call runs again later (a pushed-back
/// byte is never in that case: it needs no read, so it can't block).
fn fgetc<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    call: &str,
) -> Result<Option<i32>, DispatchError> {
    Ok(Some(match read_byte(ctx, addr, call)? {
        Byte::Got(Some(byte)) => i32::from(byte),
        Byte::Got(None) | Byte::Failed(_) => ENDSTREAMCH,
        Byte::Switched => return Ok(None),
    }))
}

/// How a [`write_bytes`] ended.
pub(crate) enum Written {
    /// It finished: the number of bytes written, or an `IoErr()` code.
    Done(Result<usize, i32>),
    /// The write blocked on a full `PIPE:` and the task was switched
    /// away from: the handler must return at once, touching nothing
    /// (the whole call runs again when the pipe has room).
    Switched,
}

/// Core of `FPutC`/`FPuts`/`FWrite`/`WriteChars` (and, via `crate::
/// dosprintf`/`crate::dosfile`'s `PutStr`, of any other call that
/// writes to an already-resolved `FileHandle*` address): writes `data`
/// to `addr`, routing through [`HandlerContext::out`] for the `Output()`
/// default handle exactly like [`crate::dosfile`]'s own `Write` handler
/// does. A write to a `PIPE:` that has no room blocks the task until it
/// does ([`crate::dospipe::write`]); `call` names the caller in the
/// error if that could never happen.
pub(crate) fn write_bytes(
    ctx: &mut HandlerContext<'_, impl Cpu>,
    addr: u32,
    data: &[u8],
    call: &str,
) -> Result<Written, DispatchError> {
    if ctx.dos.is_output_default(addr) {
        return Ok(Written::Done(
            ctx.out
                .write_all(data)
                .map(|()| data.len())
                .map_err(|e| map_io_error(&e)),
        ));
    }
    Ok(
        match crate::dospipe::write(ctx, addr, data, crate::dospipe::dos_lvo(call), call)? {
            crate::dospipe::Outcome::Done(result) => Written::Done(result),
            crate::dospipe::Outcome::Switched => Written::Switched,
        },
    )
}

/// `FGetC` (`D1` = `BPTR`). `D0` = the character read (`0..=255`), or
/// `ENDSTREAMCH` on EOF/error.
fn fgetc_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(bptr);
    let Some(value) = fgetc(ctx, addr, "FGetC")? else {
        return Ok(());
    };
    ctx.cpu.set_data_register(DataRegister(0), value as u32);
    Ok(())
}

/// `FPutC` (`D1` = `BPTR`, `D2` = character). `D0` = the character
/// written, or `ENDSTREAMCH` on error.
fn fputc_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let ch = ctx.cpu.data_register(DataRegister(2)) as u8;
    let addr = addr_from_bptr(bptr);
    let result = match write_bytes(ctx, addr, &[ch], "FPutC")? {
        Written::Done(Ok(_)) => i32::from(ch),
        Written::Done(Err(code)) => {
            ctx.dos.set_io_err(code);
            ENDSTREAMCH
        }
        Written::Switched => return Ok(()),
    };
    ctx.cpu.set_data_register(DataRegister(0), result as u32);
    Ok(())
}

/// `UnGetC` (`D1` = `BPTR`, `D2` = character, or `-1` for "whatever was
/// last read"). Goes back over the last byte read and puts the character in its
/// place, as often as bytes were read. `D0` = the character as given, or `0` if
/// there is nothing to go back over: nothing was read yet, or the last read met
/// the end of the file and the character is `-1` (measured on Kickstart 3.1 and 3.2,
/// `fixtures/doscalls`, and 3.1, `fixtures/buffills`).
fn ungetc_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let ch = ctx.cpu.data_register(DataRegister(2)) as i32;
    let addr = addr_from_bptr(bptr);
    let last = ctx
        .dos
        .last_getc
        .get_mut(&addr)
        .and_then(|read| read.pop_back());
    let result = match last {
        Some(last) => {
            let byte = if ch == ENDSTREAMCH { last } else { ch as u8 };
            ctx.dos.ungetc_buf.entry(addr).or_default().push(byte);
            ch
        }
        // Nothing was read yet, or the end was met: that goes back, or a character
        // in its place.
        None if ch == ENDSTREAMCH => {
            ctx.dos.unread_end(addr);
            0
        }
        None => match ctx.dos.read_fills.get_mut(&addr) {
            Some(fill) if fill.end == End::Met => {
                fill.end = End::No;
                ctx.dos.ungetc_buf.entry(addr).or_default().push(ch as u8);
                ch
            }
            _ => 0,
        },
    };
    ctx.cpu.set_data_register(DataRegister(0), result as u32);
    Ok(())
}

/// `FRead` (`D1` = `BPTR`, `D2` = buffer, `D3` = record size, `D4` =
/// record count). `D0` = number of *complete* records read.
fn fread_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let buf_addr = ctx.cpu.data_register(DataRegister(2));
    let block_len = ctx.cpu.data_register(DataRegister(3));
    let block_count = ctx.cpu.data_register(DataRegister(4));
    let addr = addr_from_bptr(bptr);

    let total_wanted = (block_len as u64) * (block_count as u64);
    if !crate::guestmem::guest_range_mapped(ctx.mem, buf_addr, total_wanted) {
        ctx.dos.set_io_err(crate::dosfile::ERROR_BAD_NUMBER);
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    // What an earlier, blocked attempt already took from the pipe.
    let key = (ctx.current_task, addr);
    let mut data = ctx.dos.stdio_progress.remove(&key).unwrap_or_default();
    while (data.len() as u64) < total_wanted {
        match read_byte(ctx, addr, "FRead")? {
            Byte::Got(Some(byte)) => data.push(byte),
            Byte::Got(None) | Byte::Failed(_) => break,
            Byte::Switched => {
                ctx.dos.stdio_progress.insert(key, data);
                return Ok(());
            }
        }
    }
    for (i, &byte) in data.iter().enumerate() {
        ctx.mem.write_u8(buf_addr.wrapping_add(i as u32), byte);
    }
    let got = data.len() as u64;
    let complete_records = if block_len == 0 {
        0
    } else {
        (got / u64::from(block_len)) as u32
    };
    ctx.cpu.set_data_register(DataRegister(0), complete_records);
    Ok(())
}

/// `FWrite` (`D1` = `BPTR`, `D2` = buffer, `D3` = record size, `D4` =
/// record count). `D0` = number of *complete* records written.
fn fwrite_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let buf_addr = ctx.cpu.data_register(DataRegister(2));
    let block_len = ctx.cpu.data_register(DataRegister(3));
    let block_count = ctx.cpu.data_register(DataRegister(4));
    let addr = addr_from_bptr(bptr);

    let total = (block_len as u64) * (block_count as u64);
    if !crate::guestmem::guest_range_mapped(ctx.mem, buf_addr, total) {
        ctx.dos.set_io_err(crate::dosfile::ERROR_BAD_NUMBER);
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let mut buf = Vec::with_capacity(total as usize);
    for i in 0..total {
        buf.push(ctx.mem.read_u8(buf_addr.wrapping_add(i as u32)));
    }
    let written = match write_bytes(ctx, addr, &buf, "FWrite")? {
        Written::Done(Ok(n)) => n as u64,
        Written::Done(Err(code)) => {
            ctx.dos.set_io_err(code);
            0
        }
        Written::Switched => return Ok(()),
    };
    let complete_records = if block_len == 0 {
        0
    } else {
        (written / u64::from(block_len)) as u32
    };
    ctx.cpu.set_data_register(DataRegister(0), complete_records);
    Ok(())
}

/// `FGets` (`D1` = `BPTR`, `D2` = buffer, `D3` = buffer capacity). `D0`
/// = `buf` on success, `0` on EOF/error (with nothing copied).
fn fgets_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let buf_addr = ctx.cpu.data_register(DataRegister(2));
    let cap = ctx.cpu.data_register(DataRegister(3)) as usize;
    let addr = addr_from_bptr(bptr);

    if cap == 0 {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }

    // What an earlier, blocked attempt already took from the pipe.
    let key = (ctx.current_task, addr);
    let mut line = ctx.dos.stdio_progress.remove(&key).unwrap_or_default();
    while line.len() < cap - 1 {
        let Some(c) = fgetc(ctx, addr, "FGets")? else {
            ctx.dos.stdio_progress.insert(key, line);
            return Ok(());
        };
        if c == ENDSTREAMCH {
            break;
        }
        line.push(c as u8);
        if c == b'\n' as i32 {
            break;
        }
    }
    for (i, &byte) in line.iter().enumerate() {
        ctx.mem.write_u8(buf_addr.wrapping_add(i as u32), byte);
    }
    ctx.mem
        .write_u8(buf_addr.wrapping_add(line.len() as u32), 0);

    let result = if line.is_empty() { 0 } else { buf_addr };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `FPuts` (`D1` = `BPTR`, `D2` = `CString*`). `D0` = `0` on success,
/// `ENDSTREAMCH` on error.
fn fputs_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let str_ptr = ctx.cpu.data_register(DataRegister(2));
    let addr = addr_from_bptr(bptr);
    let bytes = read_c_string(ctx.mem, str_ptr);
    let result = match write_bytes(ctx, addr, &bytes, "FPuts")? {
        Written::Done(Ok(_)) => 0,
        Written::Done(Err(code)) => {
            ctx.dos.set_io_err(code);
            ENDSTREAMCH
        }
        Written::Switched => return Ok(()),
    };
    ctx.cpu.set_data_register(DataRegister(0), result as u32);
    Ok(())
}

/// `WriteChars` (`D1` = buffer, `D2` = length). `D0` = bytes written.
/// Equivalent to `FWrite(Output(),buf,1,buflen)`.
fn write_chars_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let buf_addr = ctx.cpu.data_register(DataRegister(1));
    let len = ctx.cpu.data_register(DataRegister(2));
    let out_addr = match crate::dosfile::current_output_addr(ctx) {
        Ok(addr) => addr,
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
            return Ok(());
        }
    };
    if !crate::guestmem::guest_range_mapped(ctx.mem, buf_addr, u64::from(len)) {
        ctx.dos.set_io_err(crate::dosfile::ERROR_BAD_NUMBER);
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let mut buf = Vec::with_capacity(len as usize);
    for i in 0..len {
        buf.push(ctx.mem.read_u8(buf_addr.wrapping_add(i)));
    }
    let written = match write_bytes(ctx, out_addr, &buf, "WriteChars")? {
        Written::Done(Ok(n)) => n as u32,
        Written::Done(Err(code)) => {
            ctx.dos.set_io_err(code);
            0
        }
        Written::Switched => return Ok(()),
    };
    ctx.cpu.set_data_register(DataRegister(0), written);
    Ok(())
}

/// `Flush` (`D1` = `BPTR`). `D0` = `DOSTRUE`, always. Nothing that was written has to
/// be (see the module docs), but what was read ahead goes back to the file: what
/// `UnGetC` and `ReadItem` put back is read from there again, and `UnGetC` has
/// nothing to go back over. `IoErr()` is that of the `Seek` that does it, which there
/// is none of before the first buffered read (measured on Kickstart 3.1,
/// `fixtures/buffills`). Where there is no going back, as on a console, it is gone.
///
/// The arguments a program was started with are in the buffer of its `Input()`, so
/// they are dropped with the rest of it (issue #796). A real `Flush` cannot tell them
/// from what it read of the file, so once a part of them has been read the file moves
/// back by as many bytes as are left, if there are that many before its position
/// (`fixtures/flushargs`, the same). On `NIL:` it does nothing, and they stay.
fn flush_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    if crate::dosfilepkt::flush(ctx)? {
        return Ok(());
    }
    let file = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(file);
    if !crate::dosfilepkt::is_nil(ctx, file) {
        if let Some(unread) = ctx.dos.unread_bytes(addr) {
            let error = ctx.dos.seek_back(addr, unread).err();
            ctx.dos.set_io_err(error.unwrap_or(0));
        }
        ctx.dos.empty_read_buffer(addr);
    }
    ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
    Ok(())
}

/// `SetVBuf` (`D1` = `BPTR`, `D2` = buffer, `D3` = mode, `D4` = size).
/// `D0` = `0` (success), always -- see the module docs. A size of `-1` leaves it as
/// it is.
fn set_vbuf_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = addr_from_bptr(ctx.cpu.data_register(DataRegister(1)));
    let mode = ctx.cpu.data_register(DataRegister(3));
    let size = ctx.cpu.data_register(DataRegister(4)) as i32;
    let fill = ctx.dos.read_fills.entry(addr).or_default();
    fill.unbuffered = mode == BUF_NONE;
    if size != -1 {
        fill.size = (size.max(0) as u32).max(BUFFER_SIZE);
    }
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// Registers `FGetC`/`FPutC`/`UnGetC`/`FRead`/`FWrite`/`FGets`/`FPuts`/
/// `WriteChars`/`Flush`/`SetVBuf` onto [`DOS_LIBRARY_BASE`], looked up
/// by name through [`DOS_LVOS`]. Called from [`crate::dispatch::
/// Runtime::new`] alongside the other `dos.library` registrations.
pub fn register_dosbuf_handlers<C: Cpu + 'static>(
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
    reg!("FGetC", fgetc_handler::<C>);
    reg!("FPutC", fputc_handler::<C>);
    reg!("UnGetC", ungetc_handler::<C>);
    reg!("FRead", fread_handler::<C>);
    reg!("FWrite", fwrite_handler::<C>);
    reg!("FGets", fgets_handler::<C>);
    reg!("FPuts", fputs_handler::<C>);
    reg!("WriteChars", write_chars_handler::<C>);
    reg!("Flush", flush_handler::<C>);
    reg!("SetVBuf", set_vbuf_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::dosfile::{MODE_NEWFILE, MODE_OLDFILE};
    use crate::memory::FlatMemory;
    use crate::vfs::{Vfs, VfsConfig};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dosbuf-test-{tag}-{pid}-{n}"));
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn vfs_over(root: &Path) -> Vfs {
        Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), root.to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    // --- End-to-end: real A-line trap dispatch, matching dosfile.rs's
    // and dosanchor.rs's own test style.

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    /// `move.l #imm32,Dn`.
    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }

    /// `move.l D0,Dn`.
    fn move_d0_to_d(n: u16) -> u16 {
        0x2000 | (n << 9)
    }

    /// `jsr <disp16>(An)`.
    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }

    const RTS: u16 = 0x4E75;

    fn push_move_imm_to_d(words: &mut Vec<u16>, dn: u16, imm: u32) -> usize {
        let idx = words.len();
        words.push(move_imm_to_d(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
        idx
    }

    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }

    fn patch_imm32(words: &mut [u16], idx: usize, value: u32) {
        words[idx + 1] = (value >> 16) as u16;
        words[idx + 2] = value as u16;
    }

    /// Builds a `Runtime` around `words` placed at the program's entry
    /// point (A6 pre-seeded to `DOS_LIBRARY_BASE`), with `extra` (e.g. a
    /// C-string name, or scratch bytes for a read/write buffer) written
    /// starting at `extra_addr`, and a `Vfs` rooted at `vfs_root`
    /// installed before returning.
    fn runtime_with_program_and_extra(
        words: &[u16],
        extra_addr: u32,
        extra: &[u8],
        vfs_root: &Path,
    ) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        for (i, &b) in extra.iter().enumerate() {
            mem.write_u8(extra_addr + i as u32, b);
        }
        let load_end = entry + 0x400;
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(vfs_root));
        rt
    }

    /// `D1 = Open(name, MODE_OLDFILE/MODE_NEWFILE); D1 = D0` (the file
    /// handle survives later calls, which only ever touch D0).
    fn push_open_into_d1(words: &mut Vec<u16>, name_idx: usize, mode: i32) -> usize {
        // The caller has already pushed `move.l #imm,D1` for the name at
        // `name_idx`; this just appends the mode + call + save-to-D1.
        push_move_imm_to_d(words, 2, mode as u32);
        push_jsr(words, 6, -30); // Open(a6): D0 = BPTR or 0
        words.push(move_d0_to_d(1)); // D1 = handle
        name_idx
    }

    #[test]
    fn end_to_end_fgetc_returns_first_byte_of_file() {
        let tmp = TempDir::new("fgetc-first");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_open_into_d1(&mut words, name_idx, MODE_OLDFILE);
        push_jsr(&mut words, 6, -306); // FGetC(a6): D0 = char
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, i32::from(b'h'));
    }

    #[test]
    fn end_to_end_fgetc_returns_endstreamch_at_eof() {
        let tmp = TempDir::new("fgetc-eof");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_open_into_d1(&mut words, name_idx, MODE_OLDFILE);
        push_jsr(&mut words, 6, -306); // 'h'
        push_jsr(&mut words, 6, -306); // 'i'
        push_jsr(&mut words, 6, -306); // EOF
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, ENDSTREAMCH);
    }

    // --- A FileHandle a program copies field by field (issue #571).

    /// `D1` = a copy of the `FileHandle` whose `BPTR` is in `D6`, built as
    /// libnix's `posix_spawn()` builds one (`copy()` in `sources/nix20/
    /// extra/posix_spawn.c`, AmigaPorts/libnix): `AllocDosObject
    /// (DOS_FILEHANDLE, NULL)`, then `fh_Port` (4), `fh_Type` (8) and
    /// `fh_Arg1` (36) copied. Clobbers `D0`, `D2`, `D5`, `A0`, `A1`; the
    /// copy's address is left in `D5`. `with_arg1` false leaves `fh_Arg1`
    /// clear, which names no handle.
    fn push_copy_of_d6_into_d1(words: &mut Vec<u16>, with_arg1: bool) {
        push_move_imm_to_d(words, 1, 0); // DOS_FILEHANDLE
        push_move_imm_to_d(words, 2, 0); // no tags
        push_jsr(words, 6, -228); // AllocDosObject(a6): D0 = the new struct
        words.extend_from_slice(&[
            0x2A00, // move.l d0,d5
            0x2006, // move.l d6,d0
            0xE588, // lsl.l #2,d0
            0x2040, // movea.l d0,a0
            0x2245, // movea.l d5,a1
            0x2368, 8, 8, // move.l 8(a0),8(a1)   fh_Type
            0x2368, 4, 4, // move.l 4(a0),4(a1)   fh_Port
        ]);
        if with_arg1 {
            words.extend_from_slice(&[0x2368, 36, 36]); // fh_Arg1
        }
        words.extend_from_slice(&[
            0x2205, // move.l d5,d1
            0xE489, // lsr.l #2,d1
        ]);
    }

    /// A runtime for `words` with `extra` at `extra_addr` and, if given, a
    /// `Vfs` over `root`; the program is run and its exit code and output
    /// returned.
    fn run_words(
        words: &[u16],
        extra_addr: u32,
        extra: &[u8],
        root: Option<&Path>,
    ) -> (i32, Vec<u8>) {
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, words);
        for (i, &b) in extra.iter().enumerate() {
            mem.write_u8(extra_addr + i as u32, b);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        if let Some(root) = root {
            rt.set_vfs(vfs_over(root));
        }
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        (code, out)
    }

    /// `ReadArgs` of `?` while `Output()` is an opened `*` and the host's
    /// stdout a file. The answer is read from `NIL:`.
    #[test]
    fn a_selected_console_shows_the_template_with_stdout_in_a_file_742() {
        const STAR: u32 = 0x1_0000;
        const NIL: u32 = STAR + 4;
        const TEMPLATE: u32 = NIL + 8;
        const ARRAY: u32 = TEMPLATE + 8;
        let mut words = Vec::new();
        for (name, select) in [(STAR, -300), (NIL, -294)] {
            push_move_imm_to_d(&mut words, 1, name);
            push_move_imm_to_d(&mut words, 2, 1005);
            push_jsr(&mut words, 6, -30); // Open(name, MODE_OLDFILE)
            words.push(0x2200); // move.l d0,d1
            push_jsr(&mut words, 6, select); // SelectOutput, SelectInput
        }
        push_move_imm_to_d(&mut words, 1, TEMPLATE);
        push_move_imm_to_d(&mut words, 2, ARRAY);
        push_move_imm_to_d(&mut words, 3, 0);
        push_jsr(&mut words, 6, -798); // ReadArgs
        words.push(RTS);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        for (i, &b) in b"*\0\0\0NIL:\0\0\0\0NAME\0".iter().enumerate() {
            mem.write_u8(STAR + i as u32, b);
        }
        let config = StartConfig {
            entry: TRAP_TABLE_END,
            load_end: TRAP_TABLE_END + 0x400,
            args: vec!["?".into()],
            ..StartConfig::default()
        };
        let mut rt = Runtime::new(M68kCpu::new(), mem, config);
        rt.set_standard_files(false, true).unwrap();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(String::from_utf8_lossy(&out), "NAME: ");
    }

    #[test]
    fn a_copy_of_the_output_handle_writes_to_the_output_571() {
        let mut words = Vec::new();
        push_jsr(&mut words, 6, -60); // Output(a6)
        words.push(0x2C00); // move.l d0,d6
        push_copy_of_d6_into_d1(&mut words, true);
        push_move_imm_to_d(&mut words, 2, u32::from(b'X'));
        push_jsr(&mut words, 6, -312); // FPutC(copy, 'X')
        words.push(RTS);
        let (code, out) = run_words(&words, 0, &[], None);
        assert_eq!(code, i32::from(b'X'), "FPutC to the copy succeeded");
        assert_eq!(out, b"X");
    }

    #[test]
    fn write_to_a_copy_of_the_output_handle_counts_its_bytes_571() {
        let mut words = Vec::new();
        push_jsr(&mut words, 6, -60); // Output(a6)
        words.push(0x2C00); // move.l d0,d6
        push_copy_of_d6_into_d1(&mut words, true);
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = buffer
        push_move_imm_to_d(&mut words, 3, 5);
        push_jsr(&mut words, 6, -48); // Write(copy, buffer, 5)
        words.push(RTS);
        let buf_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, buf_idx, buf_addr);
        let (code, out) = run_words(&words, buf_addr, b"hello", None);
        assert_eq!(code, 5);
        assert_eq!(out, b"hello");
    }

    #[test]
    fn putstr_writes_to_a_selected_copy_of_the_output_handle_571() {
        // SelectOutput(copy), then PutStr, which writes to the current
        // Output(): libnix's child does this with pr_COS.
        let mut words = Vec::new();
        push_jsr(&mut words, 6, -60); // Output(a6)
        words.push(0x2C00); // move.l d0,d6
        push_copy_of_d6_into_d1(&mut words, true);
        push_jsr(&mut words, 6, -300); // SelectOutput(copy)
        let str_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = string
        push_jsr(&mut words, 6, -948); // PutStr
        words.push(RTS);
        let str_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, str_idx, str_addr);
        let (code, out) = run_words(&words, str_addr, b"through the copy\n\0", None);
        assert_eq!(code, 0, "PutStr succeeded");
        assert_eq!(out, b"through the copy\n");
    }

    #[test]
    fn a_copy_of_a_file_handle_shares_its_position_571() {
        let tmp = TempDir::new("copy-read");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_move_imm_to_d(&mut words, 2, MODE_OLDFILE as u32);
        push_jsr(&mut words, 6, -30); // Open(a6)
        words.push(0x2C00); // move.l d0,d6
        words.push(0x2206); // move.l d6,d1
        push_jsr(&mut words, 6, -306); // FGetC(original) = 'h'
        push_copy_of_d6_into_d1(&mut words, true);
        push_jsr(&mut words, 6, -306); // FGetC(copy): the next byte
        words.push(RTS);
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);
        let (code, _) = run_words(&words, name_addr, name, Some(tmp.path()));
        assert_eq!(code, i32::from(b'e'), "the copy reads on from the original");
    }

    #[test]
    fn writes_through_a_copy_and_its_original_interleave_in_order_571() {
        let tmp = TempDir::new("copy-write");
        let name = b"SYS:out.txt\0";

        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_move_imm_to_d(&mut words, 2, MODE_NEWFILE as u32);
        push_jsr(&mut words, 6, -30); // Open(a6)
        words.push(0x2C00); // move.l d0,d6
        for (through_copy, ch) in [(false, b'a'), (true, b'b'), (false, b'c')] {
            if through_copy {
                push_copy_of_d6_into_d1(&mut words, true);
            } else {
                words.push(0x2206); // move.l d6,d1
            }
            push_move_imm_to_d(&mut words, 2, u32::from(ch));
            push_jsr(&mut words, 6, -312); // FPutC
        }
        words.push(0x2206); // move.l d6,d1
        push_jsr(&mut words, 6, -36); // Close(original)
        words.push(RTS);
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);
        run_words(&words, name_addr, name, Some(tmp.path()));
        assert_eq!(fs::read(tmp.path().join("out.txt")).unwrap(), b"abc");
    }

    #[test]
    fn readitem_reads_a_selected_copy_of_a_file_handle_571() {
        // SelectInput(copy), then ReadItem(buffer, 16, NULL), which reads
        // the current Input(): "hi" is an unquoted item (ITEM_UNQUOTED = 1).
        let tmp = TempDir::new("copy-readitem");
        fs::write(tmp.path().join("f.txt"), b"hi there\n").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_move_imm_to_d(&mut words, 2, MODE_OLDFILE as u32);
        push_jsr(&mut words, 6, -30); // Open(a6)
        words.push(0x2C00); // move.l d0,d6
        push_copy_of_d6_into_d1(&mut words, true);
        push_jsr(&mut words, 6, -294); // SelectInput(copy)
        let buf_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = buffer
        push_move_imm_to_d(&mut words, 2, 16);
        push_move_imm_to_d(&mut words, 3, 0); // no CSource: Input()
        push_jsr(&mut words, 6, -810); // ReadItem
        words.push(RTS);
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);
        let (code, _) = run_words(&words, name_addr, name, Some(tmp.path()));
        assert_eq!(code, 1, "an unquoted item, not ITEM_ERROR");
    }

    #[test]
    fn a_file_handle_that_names_no_handle_is_still_an_error_571() {
        // The same copy, without fh_Arg1: nothing says which file it is.
        let mut words = Vec::new();
        push_jsr(&mut words, 6, -60); // Output(a6)
        words.push(0x2C00); // move.l d0,d6
        push_copy_of_d6_into_d1(&mut words, false);
        push_move_imm_to_d(&mut words, 2, u32::from(b'X'));
        push_jsr(&mut words, 6, -312); // FPutC
        words.push(RTS);
        let (code, out) = run_words(&words, 0, &[], None);
        assert_eq!(code, ENDSTREAMCH);
        assert!(out.is_empty());
    }

    #[test]
    fn end_to_end_fputc_writes_to_output_default() {
        let tmp = TempDir::new("fputc");

        let mut words = Vec::new();
        push_jsr(&mut words, 6, -60); // Output(a6): D0 = BPTR
        words.push(move_d0_to_d(1)); // D1 = Output() handle
        push_move_imm_to_d(&mut words, 2, u32::from(b'X'));
        push_jsr(&mut words, 6, -312); // FPutC(a6): D0 = char written
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, i32::from(b'X'));
        assert_eq!(out, b"X");
    }

    #[test]
    fn end_to_end_ungetc_pushback_then_fgetc_repeats_the_byte() {
        let tmp = TempDir::new("ungetc");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_open_into_d1(&mut words, name_idx, MODE_OLDFILE);
        push_jsr(&mut words, 6, -306); // FGetC: D0 = 'h', D1 unchanged
        push_move_imm_to_d(&mut words, 2, 0xFFFF_FFFF); // D2 = -1 ("last read")
        push_jsr(&mut words, 6, -318); // UnGetC(a6): D0 = ok flag (discarded)
        push_jsr(&mut words, 6, -306); // FGetC again: should replay 'h'
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, i32::from(b'h'));
    }

    #[test]
    fn end_to_end_fgets_reads_one_line_into_the_buffer() {
        let tmp = TempDir::new("fgets");
        fs::write(tmp.path().join("f.txt"), b"line1\nline2\n").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_open_into_d1(&mut words, name_idx, MODE_OLDFILE);
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = buf addr (patched)
        push_move_imm_to_d(&mut words, 3, 16); // D3 = capacity
        push_jsr(&mut words, 6, -336); // FGets(a6): D0 = buf addr, or 0
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, buf_addr as i32,
            "FGets should return the buffer address"
        );

        let line = read_c_string(rt.memory(), buf_addr);
        assert_eq!(line, b"line1\n");
    }

    #[test]
    fn end_to_end_fwrite_writes_complete_records() {
        let tmp = TempDir::new("fwrite");
        let name = b"SYS:blocks.dat\0";
        let payload = b"abcdef"; // 6 bytes = 3 records of 2 bytes each

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_open_into_d1(&mut words, name_idx, MODE_NEWFILE);
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = write buf (patched)
        push_move_imm_to_d(&mut words, 3, 2); // D3 = record size
        push_move_imm_to_d(&mut words, 4, 3); // D4 = record count
        push_jsr(&mut words, 6, -330); // FWrite(a6): D0 = records written
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut extra = name.to_vec();
        extra.extend_from_slice(payload);
        let mut rt = runtime_with_program_and_extra(&words, name_addr, &extra, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 3, "3 complete 2-byte records from a 6-byte buffer");
        assert_eq!(fs::read(tmp.path().join("blocks.dat")).unwrap(), payload);
    }

    #[test]
    fn end_to_end_fread_reads_only_complete_records() {
        let tmp = TempDir::new("fread");
        fs::write(tmp.path().join("f.dat"), b"abcdefg").unwrap(); // 7 bytes
        let name = b"SYS:f.dat\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_open_into_d1(&mut words, name_idx, MODE_OLDFILE);
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = read buf (patched)
        push_move_imm_to_d(&mut words, 3, 3); // D3 = record size
        push_move_imm_to_d(&mut words, 4, 2); // D4 = record count (wants 6 of 7 bytes)
        push_jsr(&mut words, 6, -324); // FRead(a6): D0 = records read
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 2, "2 complete 3-byte records available from 7 bytes");

        let read_back: Vec<u8> = (0..6).map(|i| rt.memory().read_u8(buf_addr + i)).collect();
        assert_eq!(read_back, b"abcdef");
    }

    #[test]
    fn end_to_end_flush_and_setvbuf_are_no_ops_returning_success() {
        let tmp = TempDir::new("flush-setvbuf");
        fs::write(tmp.path().join("f.txt"), b"x").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_open_into_d1(&mut words, name_idx, MODE_OLDFILE);
        push_jsr(&mut words, 6, -360); // Flush(a6): D0 = DOSTRUE
        words.push(move_d0_to_d(2)); // D2 = Flush's result, saved
        push_move_imm_to_d(&mut words, 3, 0); // D3 = buffer (unused)
        push_move_imm_to_d(&mut words, 4, 0); // D4 = mode (unused)
        // SetVBuf takes D1=fh, D2=buf, D3=mode, D4=size; reuse D1 as fh.
        words.push(move_imm_to_d(2)); // clobber D2 with 0 for the buf arg
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -366); // SetVBuf(a6): D0 = 0
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "SetVBuf always reports success (D0 = 0)");
    }
}
