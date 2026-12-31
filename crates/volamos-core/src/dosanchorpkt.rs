//! `MatchFirst`/`MatchNext`/`MatchEnd` on a volume that a handler process serves
//! (issue #115). What a scan is, and what it returns, is in
//! [`crate::dosanchor`], which does those of the runtime's own volumes; here the
//! same chain is worked through with packets.
//!
//! The packets, and their order, are those Kickstart 3.1 and 3.2 send
//! (`fixtures/dircalls`, whose output the tests expect):
//!
//! - `ACTION_IS_FILESYSTEM` first if the pattern has a colon. For a handler that
//!   is none, `MatchFirst` succeeds with the pattern itself as `fib_FileName`
//!   and no chain. If the question fails, that is the result.
//! - The literal prefix is locked by its whole name twice: without its last
//!   slash for the first node, with it for the second. An object further on is
//!   locked by its name relative to the `an_Lock` of the node before it.
//! - A directory reached by a name with no wildcard is examined twice, once to
//!   see that it is one and once to begin listing it. One that `ExNext` reported
//!   is taken at its word: a soft link counts as a directory, and an attempt to
//!   list a file is where it ends.
//! - A name that is not there (205) ends the node that looked for it, and the
//!   scan goes on in the node before; if there was no wildcard so far, and for
//!   any other error, the scan ends with it. `ExNext` failing is the end of the
//!   directory whatever the error.
//! - What is returned is as the handler lists it, in its order: nothing is
//!   sorted here.
//! - The locks are freed from the innermost out when a scan runs out, and the
//!   other way round when it is given up.
//!
//! A soft link may lead to one of the runtime's own volumes: the locks of a node
//! may be those, and each step looks at whose they are.
//!
//! As on AmigaOS, and as for a scan of the runtime's own volumes, a process that
//! ends without `MatchEnd` leaves its scan and the locks of that behind.
//!
//! The calls are made of steps ([`crate::dossteps`]): `Scan` is worked on in a
//! copy, and the guest's structures are written when a call ends.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext};
use crate::dosanchor::{
    ACHAIN_SIZE, AN_CHILD_OFFSET, AN_INFO_OFFSET, AN_LOCK_OFFSET, AN_PARENT_OFFSET, AP_BASE_OFFSET,
    AP_FLAGS_OFFSET, AP_INFO_OFFSET, AP_LAST_OFFSET, APF_DIDDIR, APF_DIR_CHANGED, APF_DODIR,
    APF_ITSWILD, APF_NOMEMERR, Component, FIB_FILENAME_OFFSET, NodeKind, encode_name,
    split_pattern, write_buf,
};
use crate::dosfile::ERROR_OBJECT_NOT_FOUND;
use crate::dosfilepkt::{ACTION_LOCATE_OBJECT, examine_into, file_system, free_lock, lock_port};
use crate::doslock::{ERROR_NO_MORE_ENTRIES, FIB_FILENAME_MAX_CHARS, FIB_SIZE, SHARED_LOCK};
use crate::dossteps::{
    Done, Flow, Search, Stop, Target, alloc, call, caught, find, following, free, once, packet,
    release, step,
};
use crate::guestmem::{addr_from_bptr, guest_name, read_c_string, write_c_string};
use crate::memory::AddressSpace;

/// `fib_DirEntryType` and `fib_EntryType`.
const FIB_DIR_ENTRY_TYPE: u32 = 4;
const FIB_ENTRY_TYPE: u32 = 120;

/// One `struct AChain`.
#[derive(Debug, Clone)]
struct Node {
    kind: NodeKind,
    achain: u32,
    /// `an_Lock`, a BPTR.
    lock: u32,
    /// What comes before a name of this directory in `ap_Buf`.
    prefix: Vec<u8>,
    /// The object it has reached: its name in the directory, or for the literal
    /// prefix all of that.
    name: Vec<u8>,
    /// Whether the one object of a literal node has been used.
    done: bool,
    /// Whether `MatchFirst` entered this node, so that a prefix's next object is
    /// the directory itself.
    entered: bool,
}

impl Node {
    /// The text of `ap_Buf` for the object it has reached.
    fn path(&self) -> Vec<u8> {
        [&self.prefix[..], &self.name].concat()
    }
}

/// A scan between two calls.
#[derive(Debug, Clone)]
pub(crate) struct Scan {
    components: Vec<Component>,
    nodes: Vec<Node>,
    /// `ap_Flags`, while a call is at work.
    flags: u8,
}

/// How an attempt to go on ended.
enum Next {
    /// The object the last node has reached is to be returned.
    Found,
    /// It is a directory just left.
    Left,
    /// The scan has run out.
    End,
}

const WHAT: [&str; 3] = ["MatchFirst", "MatchNext", "MatchEnd"];

/// `text` as something a name can be appended to.
fn with_separator(mut text: Vec<u8>) -> Vec<u8> {
    if !text.is_empty() && !text.ends_with(b":") && !text.ends_with(b"/") {
        text.push(b'/');
    }
    text
}

/// Locks `name` in the directory of `dir`, or as it is in the current directory
/// for `None`. All directories of an assign are searched for that, as `Lock()` does:
/// it is the literal prefix, and only a name that is directly after the colon is
/// looked for in the first alone, as the prefix is the assign itself then
/// (measured).
fn lock_in<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    dir: Option<u32>,
    name: &[u8],
) -> Flow<u32> {
    let target = match dir {
        None => None,
        Some(dir) => {
            let (port, _) = step(ctx, |ctx| {
                let port = lock_port(ctx.dos, ctx.mem, dir);
                Ok(Done::Pair(port.unwrap_or(0), 0))
            })?
            .pair();
            if port == 0 {
                return step(ctx, |ctx| {
                    let dir = ctx.dos.lock_amiga_path(addr_from_bptr(dir));
                    let path = host_path(dir.unwrap_or_default(), name);
                    lock_host(ctx, &path)
                })
                .map(|done| done.pair().0);
            }
            Some(Target::at(port, dir))
        }
    };
    let locked = following(
        ctx,
        what,
        name,
        target,
        Search::Object,
        |ctx, target, path| {
            let args = [target.lock, 0, SHARED_LOCK as u32, 0, 0, 0, 0];
            let names = [(1, path)];
            packet(ctx, what, target.port, ACTION_LOCATE_OBJECT, args, &names)
        },
    );
    match locked {
        Ok(((lock, error), target)) => {
            release(ctx, what, target)?;
            match lock {
                0 => Err(Stop::Dos(error as i32)),
                lock => Ok(lock),
            }
        }
        Err(Stop::Elsewhere(path)) => lock_here(ctx, path),
        Err(stop) => Err(stop),
    }
}

/// The path of `name`, as the guest has it, in the directory `dir`. The two may
/// not be in the same character set, so they are not joined as bytes.
fn host_path(mut dir: String, name: &[u8]) -> String {
    if !dir.is_empty() && !dir.ends_with([':', '/']) {
        dir.push('/');
    }
    dir + &guest_name(name)
}

/// Locks a name on one of the runtime's own volumes.
fn lock_here<C: Cpu>(ctx: &mut HandlerContext<'_, C>, path: Vec<u8>) -> Flow<u32> {
    let path = guest_name(&path);
    step(ctx, |ctx| lock_host(ctx, &path)).map(|done| done.pair().0)
}

fn lock_host<C: Cpu>(ctx: &mut HandlerContext<'_, C>, path: &str) -> Flow<Done> {
    ctx.dos
        .lock(ctx.heap, ctx.mem, path, SHARED_LOCK)
        .map(|lock| Done::Pair(lock, 0))
        .map_err(Stop::Dos)
}

impl Scan {
    /// The directory a name the last node has reached is relative to: its own,
    /// or for a chain that began with that name the current one.
    fn dir(&self) -> Option<u32> {
        let node = self.nodes.last().expect("a chain in use is not empty");
        match node.kind {
            NodeKind::Prefix => None,
            NodeKind::Component(i) if i == 0 && self.nodes.len() == 1 => {
                self.components[0].pattern.as_ref().map(|_| node.lock)
            }
            _ => Some(node.lock),
        }
    }

    /// Adds a node for the directory `name`; `false` if it is a file.
    ///
    /// `check` is whether that has to be asked, and `begin` whether what is in it
    /// will be.
    fn push<C: Cpu>(
        &mut self,
        ctx: &mut HandlerContext<'_, C>,
        what: &str,
        kind: NodeKind,
        name: &[u8],
        check: bool,
        begin: bool,
    ) -> Flow<bool> {
        let dir = if self.nodes.is_empty() {
            None
        } else {
            self.dir()
        };
        let lock = lock_in(ctx, what, dir, name)?;
        let parent = self.nodes.last().map(|node| node.achain);
        let made = (|| {
            if let Some(parent) = parent.filter(|_| check) {
                let info = parent + AN_INFO_OFFSET;
                let (_, kind) = examine_into(ctx, what, lock, info, false, |_, _| true)?;
                if kind <= 0 {
                    return Ok(None);
                }
            }
            let achain = alloc(ctx, ACHAIN_SIZE)?;
            if begin {
                let info = achain + AN_INFO_OFFSET;
                let begun = examine_into(ctx, what, lock, info, false, |_, _| true);
                if let Err(Stop::Dos(code)) = begun {
                    free(ctx, achain)?;
                    return Err(Stop::Dos(code));
                }
                begun?;
            }
            Ok(Some(achain))
        })();
        let achain = match made {
            Ok(Some(achain)) => achain,
            Ok(None) => {
                free_lock(ctx, what, lock)?;
                return Ok(false);
            }
            Err(Stop::Dos(code)) => {
                free_lock(ctx, what, lock)?;
                return Err(Stop::Dos(code));
            }
            Err(stop) => return Err(stop),
        };
        let prefix = match self.nodes.last() {
            Some(node) => with_separator(node.path()),
            None => Vec::new(),
        };
        self.nodes.push(Node {
            kind,
            achain,
            lock,
            prefix,
            name: Vec::new(),
            done: false,
            entered: false,
        });
        self.flags |= APF_DIR_CHANGED;
        Ok(true)
    }

    /// Removes the last node.
    fn pop<C: Cpu>(&mut self, ctx: &mut HandlerContext<'_, C>, what: &str) -> Flow<NodeKind> {
        let node = self.nodes.pop().expect("a chain in use is not empty");
        free_lock(ctx, what, node.lock)?;
        free(ctx, node.achain)?;
        if !self.nodes.is_empty() {
            self.flags |= APF_DIR_CHANGED;
        }
        Ok(node.kind)
    }

    /// Gives the scan up.
    fn free_chain<C: Cpu>(&mut self, ctx: &mut HandlerContext<'_, C>, what: &str) -> Flow<()> {
        for node in std::mem::take(&mut self.nodes) {
            free_lock(ctx, what, node.lock)?;
            free(ctx, node.achain)?;
        }
        Ok(())
    }

    /// Fills the last node's `an_Info` with the object `name`, which it has
    /// reached without a listing, under that name.
    fn examine_named<C: Cpu>(
        &mut self,
        ctx: &mut HandlerContext<'_, C>,
        what: &str,
        name: &[u8],
        shown: &[u8],
    ) -> Flow<()> {
        let dir = self.dir();
        let info = self.nodes.last().expect("as in dir()").achain + AN_INFO_OFFSET;
        let object = lock_in(ctx, what, dir, name)?;
        let examined = examine_into(ctx, what, object, info, false, |_, _| true);
        if let Err(Stop::Parked) = examined {
            return Err(Stop::Parked);
        }
        free_lock(ctx, what, object)?;
        examined?;
        step(ctx, |ctx| {
            set_name(ctx, info, shown);
            Ok(Done::Pair(0, 0))
        })?;
        Ok(())
    }

    /// The first node, or the first two if the first is to be entered.
    fn first<C: Cpu>(&mut self, ctx: &mut HandlerContext<'_, C>, prefix: &[u8]) -> Flow<()> {
        let what = WHAT[0];
        let entered = self.flags & APF_DODIR != 0;
        let wild = self.components[0].pattern.is_some();
        let kind = if prefix.is_empty() {
            NodeKind::Component(0)
        } else {
            NodeKind::Prefix
        };
        // Without the slash after a name.
        let name = match prefix.strip_suffix(b"/") {
            Some(name) if !name.is_empty() && !name.ends_with(b":") && !name.ends_with(b"/") => {
                name
            }
            _ => prefix,
        };
        let begin = kind != NodeKind::Prefix && wild && !entered;
        if let Err(stop) = self.push(ctx, what, kind, name, false, begin) {
            if let Stop::Dos(_) = stop {
                self.flags = self.flags & !APF_ITSWILD | APF_NOMEMERR;
            }
            return Err(stop);
        }
        let name = if kind == NodeKind::Prefix {
            prefix.to_vec()
        } else if wild {
            Vec::new()
        } else {
            encode_name(&self.components[0].text, true)
        };
        let node = &mut self.nodes[0];
        node.entered = entered;
        if entered || kind == NodeKind::Prefix {
            node.name = name;
        }
        if entered && kind != NodeKind::Prefix && !wild {
            // Nothing is known of it but the name.
            let (info, name) = (node.achain + AN_INFO_OFFSET, node.name.clone());
            step(ctx, |ctx| {
                set_name(ctx, info, &name);
                Ok(Done::Pair(0, 0))
            })?;
        }
        Ok(())
    }

    /// Goes on to the next object. An error ends the scan.
    fn advance<C: Cpu>(&mut self, ctx: &mut HandlerContext<'_, C>, what: &str) -> Flow<Next> {
        if self.flags & APF_DODIR != 0 {
            self.flags &= !APF_DODIR;
            if let Some(node) = self.nodes.last() {
                let name = node.name.clone();
                self.push(ctx, what, NodeKind::All, &name, false, true)?;
            }
        }
        while let Some(node) = self.nodes.last_mut() {
            let (kind, done) = (node.kind, node.done);
            let info = node.achain + AN_INFO_OFFSET;
            match kind {
                NodeKind::Prefix if !done => {
                    node.done = true;
                    let name = node.name.clone();
                    if node.entered {
                        self.examine_named(ctx, what, &name, b"")?;
                        return Ok(Next::Found);
                    }
                    let first = NodeKind::Component(0);
                    if self.push(ctx, what, first, &name, true, true)? {
                        continue;
                    }
                }
                NodeKind::Component(i) if self.components[i].pattern.is_none() => {
                    if !done {
                        node.done = true;
                        let last = i + 1 == self.components.len();
                        let mut name = encode_name(&self.components[i].text, true);
                        // An empty one between two separators is the parent.
                        if !last {
                            name.push(b'/');
                        }
                        node.name = name.clone();
                        let found = if last {
                            self.examine_named(ctx, what, &name, &name)
                                .map(|()| Some(Next::Found))
                        } else {
                            let next = NodeKind::Component(i + 1);
                            self.push(ctx, what, next, &name, true, true)
                                .map(|entered| entered.then_some(Next::End))
                        };
                        match found {
                            Ok(Some(Next::Found)) => return Ok(Next::Found),
                            Ok(Some(_)) => continue,
                            Ok(None) => {}
                            Err(Stop::Dos(ERROR_OBJECT_NOT_FOUND)) if i > 0 => {}
                            Err(stop) => return Err(stop),
                        }
                    }
                }
                NodeKind::Component(_) | NodeKind::All => {
                    let lock = node.lock;
                    let (pattern, next) = match kind {
                        NodeKind::Component(i) => (
                            self.components[i].pattern.as_ref(),
                            Some(i + 1).filter(|&next| next < self.components.len()),
                        ),
                        _ => (None, None),
                    };
                    let wanted = |name: &[u8], kind: i32| {
                        pattern.is_none_or(|p| crate::dospattern::full_match(p, name, true))
                            && (next.is_none() || kind > 0)
                    };
                    match examine_into(ctx, what, lock, info, true, wanted) {
                        Ok((name, _)) => {
                            self.nodes.last_mut().expect("as above").name = name.clone();
                            let Some(next) = next else {
                                return Ok(Next::Found);
                            };
                            let next = NodeKind::Component(next);
                            match self.push(ctx, what, next, &name, false, true) {
                                Ok(_) => continue,
                                Err(Stop::Dos(ERROR_OBJECT_NOT_FOUND)) => {}
                                Err(stop) => return Err(stop),
                            }
                        }
                        Err(Stop::Dos(_)) => {}
                        Err(stop) => return Err(stop),
                    }
                }
                NodeKind::Prefix => {}
            }
            // Nothing more in this node.
            if self.pop(ctx, what)? == NodeKind::All {
                self.flags |= APF_DIDDIR;
                return Ok(Next::Left);
            }
        }
        Ok(Next::End)
    }

    /// Writes what has changed to the guest's structures.
    fn publish<C: Cpu>(&self, ctx: &mut HandlerContext<'_, C>, ap: u32) {
        ctx.mem.write_u8(ap + AP_FLAGS_OFFSET, self.flags);
        let chain: Vec<u32> = self.nodes.iter().map(|node| node.achain).collect();
        let at = |i: usize| chain.get(i).copied().unwrap_or(0);
        ctx.mem.write_u32(ap + AP_BASE_OFFSET, at(0));
        let last = chain.last().copied().unwrap_or(0);
        ctx.mem.write_u32(ap + AP_LAST_OFFSET, last);
        for (i, node) in self.nodes.iter().enumerate() {
            let parent = if i == 0 { 0 } else { at(i - 1) };
            ctx.mem.write_u32(node.achain + AN_PARENT_OFFSET, parent);
            ctx.mem.write_u32(node.achain + AN_CHILD_OFFSET, at(i + 1));
            ctx.mem.write_u32(node.achain + AN_LOCK_OFFSET, node.lock);
        }
    }

    /// Copies the last node's `an_Info` to `ap_Info` and writes `ap_Buf`.
    fn show<C: Cpu>(&self, ctx: &mut HandlerContext<'_, C>, ap: u32) -> Result<(), i32> {
        let node = self.nodes.last().expect("a chain in use is not empty");
        for i in 0..FIB_SIZE {
            let byte = ctx.mem.read_u8(node.achain + AN_INFO_OFFSET + i);
            ctx.mem.write_u8(ap + AP_INFO_OFFSET + i, byte);
        }
        let path = node.path();
        let mut ends: Vec<usize> = self.nodes[1..].iter().map(|n| n.prefix.len()).collect();
        ends.push(path.len());
        write_buf(ctx.mem, ap, &path, &ends)
    }
}

/// Puts `name` in the `FileInfoBlock` at `info`.
fn set_name<C: Cpu>(ctx: &mut HandlerContext<'_, C>, info: u32, name: &[u8]) {
    let name = &name[..name.len().min(FIB_FILENAME_MAX_CHARS)];
    write_c_string(ctx.mem, info + FIB_FILENAME_OFFSET, name);
}

/// Goes on with `scan`, and finishes the call with what that gave.
fn go_on<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    what: &str,
    ap: u32,
    mut scan: Scan,
    prefix: Option<&[u8]>,
) -> Flow<(u32, Option<i32>)> {
    let next = match prefix.map(|prefix| scan.first(ctx, prefix)) {
        Some(Err(stop)) => Err(stop),
        _ => scan.advance(ctx, what),
    };
    let code = match next {
        Err(Stop::Dos(code)) => {
            scan.free_chain(ctx, what)?;
            code
        }
        Ok(Next::End) => ERROR_NO_MORE_ENTRIES,
        Ok(Next::Found | Next::Left) => scan.show(ctx, ap).err().unwrap_or(0),
        Err(stop) => return Err(stop),
    };
    scan.publish(ctx, ap);
    if scan.nodes.is_empty() {
        ctx.dos.handlers.scans.remove(&ap);
    } else {
        ctx.dos.handlers.scans.insert(ap, scan);
    }
    Ok((code as u32, Some(code)))
}

/// `ap_Flags` as the call found it.
fn flags<C: Cpu>(ctx: &mut HandlerContext<'_, C>, ap: u32) -> Flow<u8> {
    let (flags, _) = step(ctx, |ctx| {
        Ok(Done::Pair(ctx.mem.read_u8(ap + AP_FLAGS_OFFSET).into(), 0))
    })?
    .pair();
    Ok(flags as u8)
}

/// `MatchFirst(pattern, anchor)`; whether it was for a handler.
pub(crate) fn match_first<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<bool, DispatchError> {
    let what = WHAT[0];
    let pattern = read_c_string(ctx.mem, ctx.cpu.data_register(DataRegister(1)));
    let ap = ctx.cpu.data_register(DataRegister(2));
    call(ctx, 0, |ctx| {
        // An `AnchorPath` used again without `MatchEnd`.
        if let Some(mut old) = ctx.dos.handlers.scans.get(&ap).cloned() {
            old.free_chain(ctx, what)?;
        }
        let begun = begin(ctx, ap, &pattern);
        // The old one is gone, whatever became of the new.
        match begun {
            Err(stop @ (Stop::Host | Stop::Elsewhere(_))) => {
                ctx.dos.handlers.scans.remove(&ap);
                Err(stop)
            }
            Err(Stop::Dos(code)) => {
                ctx.dos.handlers.scans.remove(&ap);
                let flags = APF_ITSWILD | APF_NOMEMERR | APF_DIR_CHANGED;
                let kept = ctx.mem.read_u8(ap + AP_FLAGS_OFFSET) & !flags;
                ctx.mem.write_u8(ap + AP_FLAGS_OFFSET, kept);
                Ok((code as u32, Some(code)))
            }
            other => other,
        }
    })
}

/// Whether any directory of the assign that `path` begins with is a handler's.
fn leads_to_a_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>, path: &[u8]) -> Flow<bool> {
    let (leads, _) = once(ctx, |ctx| {
        let colon = path.iter().position(|&c| c == b':').unwrap_or(0);
        let name = guest_name(&path[..colon]);
        let locks = crate::dosdevlist::entry_for_path(ctx.mem, ctx.dos, &name)
            .map(|entry| crate::dosdevlist::assigned_locks(ctx.mem, entry));
        let mut locks = locks.unwrap_or_default().into_iter();
        let leads = locks.any(|lock| lock_port(ctx.dos, ctx.mem, lock).is_some());
        (leads.into(), 0)
    })?;
    Ok(leads != 0)
}

fn begin<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ap: u32,
    pattern: &[u8],
) -> Flow<(u32, Option<i32>)> {
    let what = WHAT[0];
    // Whose it is, too.
    let is_file_system = if pattern.contains(&b':') {
        match caught(file_system(ctx, what, pattern)) {
            // Only the first directory of the assign is known to be the runtime's
            // own. What the pattern begins with may be in one after it.
            Err(Stop::Host) if leads_to_a_handler(ctx, pattern)? => Ok((1, 0)),
            answer => answer?,
        }
    } else {
        find(ctx, what, pattern, Search::First)?;
        Ok((1, 0))
    };
    // One of the runtime's own volumes that the same `AnchorPath` was used for.
    step(ctx, |ctx| {
        crate::dosanchor::match_end(ctx.heap, ctx.mem, ctx.dos, ap);
        Ok(Done::Pair(0, 0))
    })?;
    let flags = flags(ctx, ap)? & !(APF_ITSWILD | APF_NOMEMERR | APF_DIR_CHANGED);
    let (yes, error) = is_file_system.map_err(Stop::Dos)?;
    if yes == 0 && error != 0 {
        return Err(Stop::Dos(error as i32));
    }
    if yes == 0 {
        ctx.mem.write_u8(ap + AP_FLAGS_OFFSET, flags);
        for i in 0..FIB_SIZE {
            ctx.mem.write_u8(ap + AP_INFO_OFFSET + i, 0);
        }
        for at in [FIB_DIR_ENTRY_TYPE, FIB_ENTRY_TYPE] {
            ctx.mem.write_u32(ap + AP_INFO_OFFSET + at, -1i32 as u32);
        }
        set_name(ctx, ap + AP_INFO_OFFSET, pattern);
        ctx.dos.handlers.scans.remove(&ap);
        return Ok((0, Some(0)));
    }
    // The names are the handler's bytes, one to a character.
    let text: String = pattern.iter().map(|&b| char::from(b)).collect();
    let (prefix, components) = split_pattern(&text, true).map_err(Stop::Dos)?;
    let wild = components.iter().any(|c| c.pattern.is_some());
    let scan = Scan {
        components,
        nodes: Vec::new(),
        flags: if wild { flags | APF_ITSWILD } else { flags },
    };
    go_on(ctx, what, ap, scan, Some(&encode_name(&prefix, true)))
}

/// `MatchNext(anchor)`; whether the scan is one of a handler's.
pub(crate) fn match_next<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<bool, DispatchError> {
    let ap = ctx.cpu.data_register(DataRegister(1));
    let Some(mut scan) = ctx.dos.handlers.scans.get(&ap).cloned() else {
        return Ok(false);
    };
    call(ctx, 0, |ctx| {
        scan.flags = flags(ctx, ap)? & !APF_DIR_CHANGED;
        go_on(ctx, WHAT[1], ap, scan, None)
    })
}

/// `MatchEnd(anchor)`; whether the scan was one of a handler's.
pub(crate) fn match_end<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<bool, DispatchError> {
    let ap = ctx.cpu.data_register(DataRegister(1));
    let Some(mut scan) = ctx.dos.handlers.scans.get(&ap).cloned() else {
        return Ok(false);
    };
    call(ctx, 0, |ctx| {
        scan.flags = flags(ctx, ap)?;
        scan.free_chain(ctx, WHAT[2])?;
        scan.publish(ctx, ap);
        ctx.dos.handlers.scans.remove(&ap);
        Ok((0, None))
    })
}

#[cfg(test)]
mod tests {
    use super::host_path;

    #[test]
    fn a_latin1_name_goes_into_a_directory_with_an_accent() {
        let path = host_path("DH0:\u{e9}".to_string(), b"\xfc");
        assert_eq!(path, "DH0:\u{e9}/\u{fc}");
        assert_eq!(host_path("DH0:".to_string(), b"a"), "DH0:a");
    }
}
