//! Asking the user what a requester asks, in the terminal
//! (`--ask-requesters`).
//!
//! Nothing can show a requester here, so `EasyRequestArgs` answers 0, the
//! rightmost button, which by convention is the one that gives up. That is
//! the safe answer for a program nobody watches, and a dead end for one that
//! can't go on without a "Proceed": `NewInstall` falls back from its window to
//! requesters, and aborts an installation at the first of them. So, when
//! asked to, this prints the requester on stderr and reads the button from
//! host stdin, the same input the program's own console prompts read: what
//! is typed or piped in answers both, in the order they come.
//!
//! The buttons go by the number the program gets (`intuition.doc`,
//! `EasyRequestArgs`: from the left 1, 2, and so on, and the rightmost 0) or
//! by their text. An empty line is the leftmost, the button a real requester
//! presses for left Amiga-V; the end of the input is the rightmost.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static ASK: AtomicBool = AtomicBool::new(false);

/// Sets whether requesters are asked in the terminal (`--ask-requesters`), for
/// the whole process, as [`crate::hostterm`]'s settings are: a nested
/// `System()` run asks too. Off by default.
pub fn set_ask(ask: bool) {
    ASK.store(ask, Ordering::Relaxed);
}

/// Shows the requester and returns the number of the button the user picked,
/// or `None` if requesters aren't asked. `out` is the program's output,
/// written out first so that the two come in order.
pub(crate) fn ask(out: &mut dyn Write, title: &str, text: &str, buttons: &[String]) -> Option<u32> {
    if !ASK.load(Ordering::Relaxed) {
        return None;
    }
    let _ = out.flush();
    eprint!("{}", shown(title, text, buttons));
    // A program that has the console raw (`SetMode`) gets it back so: the
    // user has to see and correct what they type.
    let raw = crate::hostterm::stdin_is_raw();
    if raw {
        let _ = crate::hostterm::set_stdin_raw(false);
    }
    let button = answer(buttons);
    if raw {
        let _ = crate::hostterm::set_stdin_raw(true);
    }
    Some(button)
}

/// Prompts until there is an answer, and returns the button's number.
fn answer(buttons: &[String]) -> u32 {
    loop {
        eprint!("> ");
        let (line, more) = read_line();
        if let Some(line) = line
            && let Some(button) = picked(&line, buttons)
        {
            // Piped answers aren't echoed, so say which one it took.
            if !crate::hostterm::stdin_is_tty() {
                eprintln!("{button}");
            }
            return button;
        }
        // Only a person can be asked again.
        if !more || !crate::hostterm::stdin_is_tty() {
            eprintln!("\nvolamos: no answer to the requester, taking 0");
            return 0;
        }
        eprintln!("volamos: not one of the buttons");
    }
}

/// The requester as text, with a line for the buttons.
fn shown(title: &str, text: &str, buttons: &[String]) -> String {
    let mut shown = format!("volamos: requester {title:?}:\n");
    for line in text.lines() {
        shown.push_str(&format!("  {line}\n"));
    }
    let list: Vec<String> = buttons
        .iter()
        .enumerate()
        .map(|(i, label)| format!("{} = {label}", number(i, buttons.len())))
        .collect();
    shown.push_str(&format!("  [{}]\n", list.join(", ")));
    shown
}

/// The number a program gets for the button at `index` of `count`.
fn number(index: usize, count: usize) -> u32 {
    if index + 1 >= count {
        0
    } else {
        index as u32 + 1
    }
}

/// The button that `line` names, if it is one.
fn picked(line: &str, buttons: &[String]) -> Option<u32> {
    let line = line.trim();
    let count = buttons.len();
    if line.is_empty() {
        return Some(number(0, count));
    }
    (0..count.max(1))
        .map(|i| (i, number(i, count)))
        .find(|(i, n)| {
            line.parse() == Ok(*n)
                || buttons
                    .get(*i)
                    .is_some_and(|label| label.trim().eq_ignore_ascii_case(line))
        })
        .map(|(_, n)| n)
}

/// A line of host stdin, or `None` at its end, and whether there may be more.
/// Taken a byte at a time, as the guest's own buffered reads are
/// (`crate::dosbuf`), so that what follows is left for the program. Only a
/// newline ends it: a carriage return before one is part of the same end, and
/// [`picked`] drops it.
fn read_line() -> (Option<String>, bool) {
    let mut line = Vec::new();
    let mut byte = [0u8];
    loop {
        match crate::hostterm::read_input(&mut byte) {
            Ok(n) if n > 0 => match byte[0] {
                b'\n' => return (Some(crate::dosdev::latin1_string(&line)), true),
                other => line.push(other),
            },
            _ if line.is_empty() => return (None, false),
            _ => return (Some(crate::dosdev::latin1_string(&line)), false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn a_button_goes_by_its_number_or_its_text() {
        let buttons = labels(&["Proceed", "Skip This Part", "Abort"]);
        assert_eq!(picked("1", &buttons), Some(1));
        assert_eq!(picked(" 2\r", &buttons), Some(2));
        assert_eq!(picked("0", &buttons), Some(0));
        assert_eq!(picked("skip this part", &buttons), Some(2));
        assert_eq!(picked("ABORT", &buttons), Some(0));
        assert_eq!(picked("", &buttons), Some(1), "the leftmost");
        assert_eq!(picked("3", &buttons), None, "there is no button 3");
        assert_eq!(picked("y", &buttons), None);
    }

    #[test]
    fn a_single_button_is_0() {
        let buttons = labels(&["Continue"]);
        assert_eq!(picked("", &buttons), Some(0));
        assert_eq!(picked("continue", &buttons), Some(0));
        assert_eq!(picked("1", &buttons), None);
        assert_eq!(picked("", &[]), Some(0), "nor is none a problem");
    }

    #[test]
    fn the_buttons_are_listed_with_their_numbers() {
        assert_eq!(
            shown("Install", "Go on?\nReally?", &labels(&["Yes", "No"])),
            "volamos: requester \"Install\":\n  Go on?\n  Really?\n  [1 = Yes, 0 = No]\n"
        );
    }
}
