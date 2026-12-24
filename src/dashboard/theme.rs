//! Escape sequences, resolved once from the terminal's actual capabilities.
//!
//! Two independent capabilities gate them:
//!
//!   * `tty` — cursor/screen *control* (hide cursor, clear, home, erase line).
//!     Off a TTY these are noise, so they collapse to "".
//!   * `color` — SGR *color* (bold/dim/colors). Honors NO_COLOR, TERM=dumb,
//!     `--no-color`, and the no-TTY case.
//!
//! Both default to full color (`COLOR`) before [`init`], so unit tests — which
//! never initialize the palette — measure the same visible widths.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub(crate) hide_cursor: &'static str,
    pub(crate) show_cursor: &'static str,
    pub(crate) clear: &'static str,
    pub(crate) home: &'static str,
    pub(crate) erase_line: &'static str,
    pub(crate) reset: &'static str,
    pub(crate) bold: &'static str,
    pub(crate) dim: &'static str,
    pub(crate) green: &'static str,
    pub(crate) yellow: &'static str,
    pub(crate) red: &'static str,
    pub(crate) cyan: &'static str,
}

pub(crate) const COLOR: Palette = Palette {
    hide_cursor: "\x1b[?25l",
    show_cursor: "\x1b[?25h",
    clear: "\x1b[2J",
    home: "\x1b[H",
    erase_line: "\x1b[2K",
    reset: "\x1b[0m",
    bold: "\x1b[1m",
    dim: "\x1b[2m",
    green: "\x1b[32m",
    yellow: "\x1b[33m",
    red: "\x1b[31m",
    cyan: "\x1b[36m",
};

static PALETTE: OnceLock<Palette> = OnceLock::new();
static IS_TTY: AtomicBool = AtomicBool::new(false);

/// The active palette. Falls back to full color before [`init`] so any
/// pre-init formatting (and the unit tests) still render visible escapes.
pub(crate) fn pal() -> Palette {
    *PALETTE.get().unwrap_or(&COLOR)
}

/// Whether stdout was a TTY when the palette was installed. Read from the
/// signal handler, so it must stay a plain atomic.
pub(crate) fn is_tty() -> bool {
    IS_TTY.load(Ordering::SeqCst)
}

/// Decide whether color is allowed, following the conventional precedence:
/// explicit `--no-color` < `NO_COLOR` < `TERM=dumb` < "is stdout a TTY".
pub(crate) fn color_enabled(tty: bool, no_color_flag: bool) -> bool {
    if no_color_flag {
        return false;
    }
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if std::env::var_os("TERM").is_some_and(|v| v == "dumb") {
        return false;
    }
    tty
}

/// Install the process-wide palette once, from the resolved capabilities.
pub(crate) fn init(tty: bool, color: bool) {
    IS_TTY.store(tty, Ordering::SeqCst);
    let p = Palette {
        hide_cursor: if tty { COLOR.hide_cursor } else { "" },
        show_cursor: if tty { COLOR.show_cursor } else { "" },
        clear: if tty { COLOR.clear } else { "" },
        home: if tty { COLOR.home } else { "" },
        erase_line: if tty { COLOR.erase_line } else { "" },
        reset: if color { COLOR.reset } else { "" },
        bold: if color { COLOR.bold } else { "" },
        dim: if color { COLOR.dim } else { "" },
        green: if color { COLOR.green } else { "" },
        yellow: if color { COLOR.yellow } else { "" },
        red: if color { COLOR.red } else { "" },
        cyan: if color { COLOR.cyan } else { "" },
    };
    let _ = PALETTE.set(p);
}

/// Green below 40% of the rail, yellow to 75%, red above.
pub(crate) fn heat(frac: f32) -> &'static str {
    let p = pal();
    if frac < 0.40 {
        p.green
    } else if frac < 0.75 {
        p.yellow
    } else {
        p.red
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_flag_wins() {
        assert!(!color_enabled(true, true));
    }

    #[test]
    fn color_needs_a_tty() {
        assert!(!color_enabled(false, false));
    }

    #[test]
    fn heat_escalates_with_load() {
        assert_eq!(heat(0.0), COLOR.green);
        assert_eq!(heat(0.5), COLOR.yellow);
        assert_eq!(heat(0.9), COLOR.red);
    }
}
