//! `--profile FILE` and `--coverage FILE` output (issue #456): turns what
//! [`volamos_core::profile::Profiler`] recorded -- costs by instruction
//! address, and calls by entry address -- into names and source lines, and
//! writes it in a format existing viewers read.
//!
//! - **`--profile FILE`** writes a [callgrind] file (read by `kcachegrind`,
//!   `qcachegrind`, `callgrind_annotate` and others): self cost per function
//!   and source line, and the call graph with inclusive cost. A table of the
//!   heaviest functions goes to stderr too.
//! - **`--coverage FILE`** writes [lcov] `.info`: for each source file the
//!   `LINE` debug info names, how many times each line's code was entered,
//!   zero for the lines that never ran.
//!
//! [callgrind]: https://valgrind.org/docs/manual/cl-format.html
//! [lcov]: https://github.com/linux-test-project/lcov
//!
//! # Names
//!
//! A function is the stretch of code from one *boundary* to the next, where
//! the boundaries are the program's `HUNK_SYMBOL` entries and every address
//! the profile saw a call go to. A symbol names it; a boundary that is only
//! a call target, in a hunk with no symbol before it, is `hunk<N>+0x<off>`,
//! so a binary with no debug hunks at all can still be profiled by hunk and
//! offset. The program's start counts as a boundary. Functions with the
//! same name -- a symbol and a call target inside it -- are one.
//!
//! # Cycles
//!
//! Under `--clock-mhz` every cost has cycles as well as instructions, and
//! both are written; without it only instructions are counted, and that is
//! all the report says. Time inside the library handlers is not in either,
//! since they run in no emulated time; the table lists how many calls each
//! served, as the `--clock-mhz` exit report does.
//!
//! # PowerPC code
//!
//! What it cost ([`Costs`] of its own) can't be added to the 68k's: the two
//! processors' cycles are not the same length. In the callgrind file it has
//! event types of its own, after the 68k's, and its functions are in the
//! object `PowerPC`, so that one with the name of a 68k function stays apart
//! from it. A line with fewer costs than there are event types has none of the
//! rest, so the 68k's are written as ever. On stderr it has its own table.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use volamos_core::loader::{HunkFile, LoadResult};
use volamos_core::profile::{Cost, Costs, Profiler};

/// What the loader knows about one hunk, decoded once.
struct HunkInfo {
    /// Where the hunk was loaded.
    base: u32,
    size: u32,
    /// `(name, absolute address)`, ascending.
    symbols: Vec<(String, u32)>,
    /// `(file, line, absolute address)`, ascending by address.
    lines: Vec<(String, u32, u32)>,
}

/// Maps guest addresses to function names and source lines.
pub struct Resolver {
    hunks: Vec<HunkInfo>,
    /// Every function start, ascending, with the hunk it is in.
    boundaries: Vec<u32>,
}

impl Resolver {
    /// A resolver for a program loaded as `load` from `file`, with
    /// `entries` -- the addresses its calls went to -- as further function
    /// starts.
    pub fn new(file: &HunkFile, load: &LoadResult, entries: impl Iterator<Item = u32>) -> Self {
        let hunks: Vec<HunkInfo> = file
            .hunks
            .iter()
            .zip(&load.hunk_addrs)
            .map(|(hunk, &base)| HunkInfo {
                base,
                size: hunk.reserved_size as u32,
                symbols: hunk
                    .symbol_table()
                    .entries()
                    .iter()
                    .map(|(name, value)| (name.clone(), base + value))
                    .collect(),
                lines: hunk
                    .line_info()
                    .entries()
                    .map(|(file, line, offset)| (file.to_string(), line, base + offset))
                    .collect(),
            })
            .collect();
        let mut boundaries: Vec<u32> = hunks
            .iter()
            .flat_map(|h| h.symbols.iter().map(|(_, addr)| *addr))
            .chain(entries)
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        Self { hunks, boundaries }
    }

    fn hunk_of(&self, addr: u32) -> Option<(usize, &HunkInfo)> {
        self.hunks
            .iter()
            .enumerate()
            .find(|(_, h)| addr >= h.base && addr - h.base < h.size)
    }

    /// The start of the function `addr` is in: the greatest boundary at or
    /// below it, in the same hunk; or the hunk's start.
    pub fn function_start(&self, addr: u32) -> u32 {
        let Some((_, hunk)) = self.hunk_of(addr) else {
            return addr;
        };
        let i = self.boundaries.partition_point(|&b| b <= addr);
        match i.checked_sub(1).map(|i| self.boundaries[i]) {
            Some(b) if b >= hunk.base => b,
            _ => hunk.base,
        }
    }

    /// The same for PowerPC code. If it is outside the hunks, as all of a
    /// PowerUP program is, what was called last before `addr` and not far from
    /// it. The 68k's isn't taken for that: a disk library's functions are
    /// called at their vectors, which are not where the code is.
    fn powerpc_function_start(&self, addr: u32) -> u32 {
        const FAR: u32 = 0x4000;
        if self.hunk_of(addr).is_some() {
            return self.function_start(addr);
        }
        let i = self.boundaries.partition_point(|&b| b <= addr);
        let before = i.checked_sub(1).map(|i| self.boundaries[i]);
        before
            .filter(|&b| addr - b < FAR && self.hunk_of(b).is_none())
            .unwrap_or(addr)
    }

    /// The name of the function that starts at `start`.
    pub fn name(&self, start: u32) -> String {
        let Some((index, hunk)) = self.hunk_of(start) else {
            return format!("{start:#010x}");
        };
        // The nearest symbol at or before the address, in this hunk.
        let i = hunk.symbols.partition_point(|(_, a)| *a <= start);
        match i.checked_sub(1).map(|i| &hunk.symbols[i]) {
            Some((name, a)) if *a == start => name.clone(),
            Some((name, a)) => format!("{name}+{:#x}", start - a),
            None => format!("hunk{index}+{:#x}", start - hunk.base),
        }
    }

    /// The source file and line of the code at `addr`, if the `LINE`
    /// info covers it.
    pub fn line(&self, addr: u32) -> Option<(&str, u32)> {
        let (_, hunk) = self.hunk_of(addr)?;
        let i = hunk.lines.partition_point(|(_, _, a)| *a <= addr);
        let (file, line, _) = hunk.lines.get(i.checked_sub(1)?)?;
        Some((file.as_str(), *line))
    }
}

/// How a cost is written: instructions alone, or with cycles.
#[derive(Clone, Copy)]
struct Events {
    cycles: bool,
    /// Written after as many zeros as the 68k has costs.
    powerpc: bool,
}

impl Events {
    fn header(self) -> &'static str {
        match (self.powerpc, self.cycles) {
            (false, true) => "Instructions Cycles",
            (false, false) => "Instructions",
            (true, true) => "PPCInstructions PPCCycles",
            (true, false) => "PPCInstructions",
        }
    }

    fn write(self, out: &mut String, cost: Cost) {
        if self.powerpc {
            out.push_str(if self.cycles { "0 0 " } else { "0 " });
        }
        self.write_own(out, cost);
    }

    /// Only this processor's.
    fn write_own(self, out: &mut String, cost: Cost) {
        let _ = write!(out, "{}", cost.instructions);
        if self.cycles {
            let _ = write!(out, " {}", cost.cycles);
        }
    }
}

/// A function's totals in a profile.
#[derive(Default, Clone, Copy)]
struct Row {
    own: Cost,
    inclusive: Cost,
    calls: u64,
}

/// Self cost per `(function start, file, line)`, with `file` `None` and
/// `line` 0 where there is no `LINE` info.
type SelfCosts = BTreeMap<(u32, Option<String>, u32), Cost>;

/// The self-cost lines of each `(function start, file)` block of the
/// callgrind file: `(line, cost)`.
type Blocks = BTreeMap<(u32, Option<String>), Vec<(u32, Cost)>>;

/// Everything [`callgrind`] and the table need, worked out once.
struct Report {
    rows: BTreeMap<u32, Row>,
    own: SelfCosts,
    /// `(caller start, callee start, line of the call)` to the edge's
    /// calls and cost; the line is 0 where there is no `LINE` info.
    edges: BTreeMap<(u32, u32, u32), volamos_core::profile::Edge>,
    events: Events,
}

/// `root` is where the program starts, in the 68k's costs. The PowerPC's have
/// none: the system calls the functions its code starts with.
fn analyse(costs: &Costs, root: Option<u32>, cycles: bool, resolver: &Resolver) -> Report {
    let events = Events {
        cycles,
        powerpc: root.is_none(),
    };
    let function_start = |addr| match events.powerpc {
        true => resolver.powerpc_function_start(addr),
        false => resolver.function_start(addr),
    };
    let mut rows: BTreeMap<u32, Row> = BTreeMap::new();
    let mut own = SelfCosts::new();
    for (&pc, &cost) in costs.by_pc() {
        let start = function_start(pc);
        let row = rows.entry(start).or_default();
        row.own.instructions += cost.instructions;
        row.own.cycles += cost.cycles;
        let (file, line) = match resolver.line(pc) {
            Some((file, line)) => (Some(file.to_string()), line),
            None => (None, 0),
        };
        let entry = own.entry((start, file, line)).or_default();
        entry.instructions += cost.instructions;
        entry.cycles += cost.cycles;
    }
    for (&entry, function) in costs.functions() {
        let start = function_start(entry);
        let row = rows.entry(start).or_default();
        row.calls += function.calls;
        row.inclusive.instructions += function.inclusive.instructions;
        row.inclusive.cycles += function.inclusive.cycles;
    }
    // The program's own start is also entered once, by the system, and that
    // outermost activation takes the whole run: it is the function's
    // inclusive cost, recursion or not.
    if let Some(root) = root {
        let row = rows.entry(resolver.function_start(root)).or_default();
        row.calls += 1;
        row.inclusive = costs.total();
    }
    let mut edges: BTreeMap<(u32, u32, u32), volamos_core::profile::Edge> = BTreeMap::new();
    for (&(caller, site, callee), edge) in costs.edges() {
        let key = (
            function_start(caller),
            function_start(callee),
            resolver.line(site).map_or(0, |(_, line)| line),
        );
        let merged = edges.entry(key).or_default();
        merged.calls += edge.calls;
        merged.inclusive.instructions += edge.inclusive.instructions;
        merged.inclusive.cycles += edge.inclusive.cycles;
    }
    Report {
        rows,
        own,
        edges,
        events,
    }
}

/// The file a function is in, for callgrind's `fl=`: the file of its first
/// line, or `???`.
fn function_file(resolver: &Resolver, start: u32) -> String {
    resolver
        .line(start)
        .map_or_else(|| "???".to_string(), |(file, _)| file.to_string())
}

/// The callgrind text for a profile of `command`, with what its PowerPC code
/// cost, if it has run any.
pub fn callgrind(
    profiler: &Profiler,
    powerpc: Option<&Costs>,
    resolver: &Resolver,
    command: &str,
) -> String {
    // For both: the PowerPC's columns come after the 68k's.
    let cycles = [Some(profiler.costs()), powerpc]
        .into_iter()
        .flatten()
        .any(|costs| costs.total().cycles > 0);
    let report = analyse(profiler.costs(), Some(profiler.root()), cycles, resolver);
    let powerpc = powerpc.map(|costs| (costs, analyse(costs, None, cycles, resolver)));
    let mut out = String::new();
    let _ = writeln!(out, "# callgrind format");
    let _ = writeln!(out, "version: 1");
    let _ = writeln!(out, "creator: volamos {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "cmd: {command}");
    let _ = writeln!(out, "positions: line");
    let _ = write!(out, "events: {}", report.events.header());
    if let Some((_, powerpc)) = &powerpc {
        let _ = write!(out, " {}", powerpc.events.header());
    }
    out.push_str("\nsummary: ");
    report.events.write(&mut out, profiler.costs().total());
    if let Some((costs, powerpc)) = &powerpc {
        out.push(' ');
        powerpc.events.write_own(&mut out, costs.total());
    }
    out.push('\n');
    write_functions(&mut out, &report, resolver);
    if let Some((_, powerpc)) = &powerpc {
        out.push_str("\nob=PowerPC\n");
        write_functions(&mut out, powerpc, resolver);
    }
    out
}

/// The part of the callgrind text about one processor's functions.
fn write_functions(out: &mut String, report: &Report, resolver: &Resolver) {
    // One block per (function, file): its self cost lines, then its calls.
    let mut blocks: Blocks = BTreeMap::new();
    for ((start, file, line), cost) in &report.own {
        blocks
            .entry((*start, file.clone()))
            .or_default()
            .push((*line, *cost));
    }
    // A function that only calls (no self cost recorded) still needs a block.
    for (caller, _, _) in report.edges.keys() {
        if !blocks.keys().any(|(start, _)| start == caller) {
            blocks.entry((*caller, None)).or_default();
        }
    }
    let mut calls_written: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for ((start, file), lines) in &blocks {
        let _ = writeln!(
            out,
            "\nfl={}",
            file.clone()
                .unwrap_or_else(|| function_file(resolver, *start))
        );
        let _ = writeln!(out, "fn={}", resolver.name(*start));
        for (line, cost) in lines {
            let _ = write!(out, "{line} ");
            report.events.write(out, *cost);
            out.push('\n');
        }
        // The calls go in the function's first block only.
        if calls_written.insert(*start) {
            for ((caller, callee, site_line), edge) in &report.edges {
                if caller != start {
                    continue;
                }
                let _ = writeln!(out, "cfl={}", function_file(resolver, *callee));
                let _ = writeln!(out, "cfn={}", resolver.name(*callee));
                let target_line = resolver.line(*callee).map_or(0, |(_, line)| line);
                let _ = writeln!(out, "calls={} {target_line}", edge.calls);
                // The line the call was made from, so a viewer can show which
                // line of the caller the cost belongs to.
                let _ = write!(out, "{site_line} ");
                report.events.write(out, edge.inclusive);
                out.push('\n');
            }
        }
    }
}

/// How many functions the stderr table lists.
const TABLE_ROWS: usize = 15;

/// The table of the heaviest functions that goes to stderr, and the
/// library calls beside it.
pub fn table(profiler: &Profiler, resolver: &Resolver, library_calls: &[(String, u64)]) -> String {
    let root = Some(profiler.root());
    functions_table(profiler.costs(), root, resolver) + &calls_line(library_calls)
}

/// The same for PowerPC code.
pub fn powerpc_table(costs: &Costs, resolver: &Resolver) -> String {
    functions_table(costs, None, resolver)
}

fn functions_table(costs: &Costs, root: Option<u32>, resolver: &Resolver) -> String {
    let cycles = costs.total().cycles > 0;
    let report = analyse(costs, root, cycles, resolver);
    let by_cycles = report.events.cycles;
    let weight = |c: Cost| if by_cycles { c.cycles } else { c.instructions };
    let total = weight(costs.total()).max(1);
    let unit = if by_cycles { "cycles" } else { "instructions" };
    let mut rows: Vec<(&u32, &Row)> = report.rows.iter().collect();
    rows.sort_by(|a, b| {
        weight(b.1.own)
            .cmp(&weight(a.1.own))
            .then_with(|| a.0.cmp(b.0))
    });
    let mut out = String::new();
    let _ = writeln!(
        out,
        "volamos: profile: {} {}instructions{}, by function ({unit}):",
        costs.total().instructions,
        if report.events.powerpc {
            "PowerPC "
        } else {
            ""
        },
        if by_cycles {
            format!(", {} cycles", costs.total().cycles)
        } else {
            String::new()
        }
    );
    let _ = writeln!(
        out,
        "volamos:   {:>6} {:>12} {:>12} {:>8}  function",
        "self%", "self", "inclusive", "calls"
    );
    for (start, row) in rows.iter().take(TABLE_ROWS) {
        let _ = writeln!(
            out,
            "volamos:   {:>5.1}% {:>12} {:>12} {:>8}  {}",
            100.0 * weight(row.own) as f64 / total as f64,
            weight(row.own),
            weight(row.inclusive),
            row.calls,
            resolver.name(**start)
        );
    }
    if rows.len() > TABLE_ROWS {
        let _ = writeln!(out, "volamos:   ... and {} more", rows.len() - TABLE_ROWS);
    }
    out
}

/// How many library calls there were, and the most frequent.
fn calls_line(library_calls: &[(String, u64)]) -> String {
    let mut out = String::new();
    if !library_calls.is_empty() {
        let calls: u64 = library_calls.iter().map(|(_, n)| n).sum();
        let top = library_calls
            .iter()
            .take(5)
            .map(|(name, n)| format!("{name} x{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "volamos: {calls} library calls, in no emulated time: {top}{}",
            if library_calls.len() > 5 {
                format!(", and {} more", library_calls.len() - 5)
            } else {
                String::new()
            }
        );
    }
    out
}

/// The lcov `.info` text for what the program ran: every line of the
/// `LINE` info, with how many times its code was entered. Empty when the
/// program has no `LINE` info at all. A line is one processor's or the other's,
/// so the two counts are added.
pub fn lcov(
    profiler: &Profiler,
    powerpc: Option<&Costs>,
    file: &HunkFile,
    load: &LoadResult,
) -> String {
    let entered = |costs: &Costs, addr: u32| costs.by_pc().get(&addr).map_or(0, |c| c.instructions);
    // `(file, line)` to the times entered, summed over the line's pieces of
    // code (a line can have several: a loop's test and its body).
    let mut lines: BTreeMap<String, BTreeMap<u32, u64>> = BTreeMap::new();
    for (hunk, &base) in file.hunks.iter().zip(&load.hunk_addrs) {
        for (source, line, offset) in hunk.line_info().entries() {
            let addr = base + offset;
            let hits =
                entered(profiler.costs(), addr) + powerpc.map_or(0, |costs| entered(costs, addr));
            *lines
                .entry(source.to_string())
                .or_default()
                .entry(line)
                .or_default() += hits;
        }
    }
    let mut out = String::new();
    for (source, lines) in &lines {
        let _ = writeln!(out, "TN:");
        let _ = writeln!(out, "SF:{source}");
        for (line, hits) in lines {
            let _ = writeln!(out, "DA:{line},{hits}");
        }
        let _ = writeln!(out, "LF:{}", lines.len());
        let _ = writeln!(out, "LH:{}", lines.values().filter(|&&h| h > 0).count());
        let _ = writeln!(out, "end_of_record");
    }
    out
}

/// Writes `text` to `path`, as a note on stderr if it cannot be: a report
/// is not worth failing the run for.
pub fn write(flag: &str, path: &Path, text: &str) {
    if let Err(e) = std::fs::write(path, text) {
        eprintln!("volamos: {flag} {}: {e}", path.display());
    }
}

/// Function starts that calls went to, for [`Resolver::new`].
pub fn entries<'a>(
    profiler: &'a Profiler,
    powerpc: Option<&'a Costs>,
) -> impl Iterator<Item = u32> + 'a {
    [Some(profiler.costs()), powerpc]
        .into_iter()
        .flatten()
        .flat_map(|costs| costs.functions().keys().copied())
        .chain(std::iter::once(profiler.root()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver(boundaries: &[u32]) -> Resolver {
        let hunk = HunkInfo {
            base: 0x2000,
            size: 0x100,
            symbols: Vec::new(),
            lines: Vec::new(),
        };
        Resolver {
            hunks: vec![hunk],
            boundaries: boundaries.to_vec(),
        }
    }

    #[test]
    fn powerpc_code_outside_the_program_is_in_the_function_called_before_it() {
        let resolver = resolver(&[0x1000, 0x2010, 0x3000]);
        assert_eq!(resolver.powerpc_function_start(0x1040), 0x1000);
        assert_eq!(resolver.powerpc_function_start(0x2004), 0x2000);
        assert_eq!(resolver.powerpc_function_start(0x3040), 0x3000);
        // Nothing before, only the program, and too far.
        assert_eq!(resolver.powerpc_function_start(0x0800), 0x0800);
        assert_eq!(resolver.powerpc_function_start(0x2200), 0x2200);
        assert_eq!(resolver.powerpc_function_start(0x9000), 0x9000);
        assert_eq!(resolver.function_start(0x1040), 0x1040);
    }

    /// With `--clock-mhz`, PowerPC code can be too short to take a cycle.
    #[test]
    fn powerpc_costs_come_after_all_of_the_68ks() {
        use volamos_core::m68kops::ControlFlowOp;
        let mut profiler = Profiler::new(0x2000);
        let cost = Cost {
            instructions: 1,
            cycles: 4,
        };
        profiler.instruction(0x2000, cost, ControlFlowOp::Other, 0x2002, 0, false, 0);
        let none = Costs::default();
        let text = callgrind(&profiler, Some(&none), &resolver(&[0x2000]), "prog");
        let events = "\nevents: Instructions Cycles PPCInstructions PPCCycles\nsummary: 1 4 0 0\n";
        assert!(text.contains(events), "{text}");
    }
}
