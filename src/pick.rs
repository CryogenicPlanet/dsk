//! Choosing from a short list with the arrow keys, for `dsk setup`.

use crate::error::{Context, Error, Result};
use crate::render::{accent, bold, dim};
use std::io::Write;

const INPUT: i32 = libc::STDIN_FILENO;

pub struct Item {
    pub label: String,
    /// Shown faintly beside it.
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Enter,
    Cancel,
    Char(char),
    Other,
}

/// What is selected so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub at: usize,
    pub on: Vec<bool>,
    /// Any number of items, or else just the one under the cursor.
    pub many: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Continue,
    Done,
    Cancelled,
}

impl Choice {
    pub fn press(&mut self, key: Key) -> Next {
        let count = self.on.len();
        match key {
            Key::Up | Key::Char('k') => self.at = (self.at + count - 1) % count,
            Key::Down | Key::Char('j') => self.at = (self.at + 1) % count,
            Key::Enter => return Next::Done,
            Key::Cancel | Key::Char('q') => return Next::Cancelled,
            Key::Char(' ') if self.many => self.on[self.at] = !self.on[self.at],
            Key::Char('a') if self.many => {
                let all = self.on.iter().all(|on| *on);
                self.on.fill(!all);
            }
            Key::Char(digit @ '1'..='9') => {
                let at = digit as usize - '1' as usize;
                if at < count {
                    self.at = at;
                    if self.many {
                        self.on[at] = !self.on[at];
                    }
                }
            }
            Key::Char(_) | Key::Other => {}
        }
        Next::Continue
    }

    fn picked(&self) -> Vec<usize> {
        if self.many { (0..self.on.len()).filter(|i| self.on[*i]).collect() } else { vec![self.at] }
    }
}

/// Delivers each key at once and unseen, until dropped.
struct Raw(libc::termios);

impl Raw {
    fn new() -> Result<Raw> {
        // SAFETY: termios is plain data, filled in by the call.
        let mut old: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(INPUT, &mut old) } != 0 {
            return Err(std::io::Error::last_os_error()).context("reading the terminal's settings");
        }
        let mut new = old;
        // Ctrl-C arrives as a key too, so that the terminal is always restored.
        new.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
        new.c_cc[libc::VMIN] = 1;
        new.c_cc[libc::VTIME] = 0;
        // SAFETY: settings that came from this terminal.
        if unsafe { libc::tcsetattr(INPUT, libc::TCSADRAIN, &new) } != 0 {
            return Err(std::io::Error::last_os_error()).context("changing the terminal's settings");
        }
        // No cursor, and no wrapping: a wrapped line would upset the redrawing.
        print!("\x1b[?25l\x1b[?7l");
        Ok(Raw(old))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        print!("\x1b[?7h\x1b[?25h");
        let _ = std::io::stdout().flush();
        // SAFETY: as in `new`.
        unsafe { libc::tcsetattr(INPUT, libc::TCSADRAIN, &self.0) };
    }
}

/// Unbuffered, so that keys typed ahead are left for the next question.
fn byte() -> Option<u8> {
    let mut byte = 0u8;
    // SAFETY: reads at most one byte into `byte`.
    (unsafe { libc::read(INPUT, (&raw mut byte).cast(), 1) } == 1).then_some(byte)
}

/// Whether more of an escape sequence follows; a lone Escape has nothing.
fn more() -> bool {
    let mut poll = libc::pollfd { fd: INPUT, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid entry.
    unsafe { libc::poll(&mut poll, 1, 50) > 0 }
}

fn key() -> Key {
    match byte() {
        None | Some(3 | 4) => Key::Cancel,
        Some(b'\r' | b'\n') => Key::Enter,
        Some(27) if !more() => Key::Cancel,
        Some(27) => {
            if !matches!(byte(), Some(b'[' | b'O')) {
                return Key::Other;
            }
            // Parameters, then one letter that says which key it was.
            match std::iter::from_fn(byte).find(|b| (0x40..=0x7e).contains(b)) {
                Some(b'A') => Key::Up,
                Some(b'B') => Key::Down,
                _ => Key::Other,
            }
        }
        Some(b) if b.is_ascii_graphic() || b == b' ' => Key::Char(char::from(b)),
        Some(_) => Key::Other,
    }
}

fn lines(items: &[Item], choice: &Choice) -> Vec<String> {
    let width = items.iter().map(|i| i.label.chars().count()).max().unwrap_or(0);
    let keys = if choice.many { "↑↓ move   space select   a all   enter confirm   esc cancel" } else { "↑↓ move   enter confirm   esc cancel" };
    let rows = items.iter().enumerate().map(|(i, item)| {
        let here = i == choice.at;
        let cursor = if here { accent("❯") } else { " ".into() };
        let mark = match (choice.many, choice.on[i]) {
            (false, _) => String::new(),
            (true, true) => accent("◉ "),
            (true, false) => dim("◯ "),
        };
        let label = format!("{:<width$}", item.label);
        format!("{cursor} {mark}{}  {}", if here { bold(&label) } else { label }, dim(&item.note)).trim_end().to_owned()
    });
    rows.chain([String::new(), dim(keys)]).collect()
}

/// Shows the list and returns what was chosen, or `None` if cancelled. The list
/// disappears again, so the caller says what came of it.
pub fn pick(items: &[Item], many: bool) -> Result<Option<Vec<usize>>> {
    if items.is_empty() {
        return Ok(None);
    }
    if std::env::var_os("TERM").is_none_or(|t| t == "dumb") {
        return Err(Error::Usage("this terminal can't show a list to choose from; name the agents instead, as in `dsk setup claude codex`".into()));
    }
    let mut choice = Choice { at: 0, on: vec![true; items.len()], many };
    let raw = Raw::new()?;
    let next = loop {
        let lines = lines(items, &choice);
        println!("{}", lines.join("\n"));
        std::io::stdout().flush().context("showing the list")?;
        let next = choice.press(key());
        // Back up to the first line, and clear from there.
        print!("\x1b[{}A\r\x1b[J", lines.len());
        if next != Next::Continue {
            break next;
        }
    };
    drop(raw);
    Ok((next == Next::Done).then(|| choice.picked()))
}
