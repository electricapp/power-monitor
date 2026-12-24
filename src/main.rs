#[cfg(test)]
mod alloc_meter;
mod args;
mod clock;
mod collect_cmd;
mod completion_cmd;
mod dashboard;
mod doctor_cmd;
mod fan_cmd;
mod http;
mod man_cmd;
mod pipe_cmd;
mod seqlock;
mod serve_cmd;

#[cfg(test)]
#[global_allocator]
static ALLOC: alloc_meter::CountingAllocator = alloc_meter::CountingAllocator;

use std::io::Write;
use std::sync::atomic::Ordering;

use dashboard::{RUNNING, theme};

// ── Signals ──────────────────────────────────────────────────────────────────

unsafe extern "C" {
    // `handler` is a `void (*)(int)`, passed as a pointer-sized value so the
    // same declaration can install a real handler or the special SIG_DFL (0).
    fn signal(sig: i32, handler: usize) -> usize;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
}

const SIG_DFL: usize = 0;
const SIGINT: i32 = 2;
const SIGPIPE: i32 = 13;
const SIGTERM: i32 = 15;

/// Restore the default SIGPIPE action. Rust ignores SIGPIPE at startup, which
/// turns a closed downstream pipe (`power-monitor pipe | head`) into an EPIPE
/// that makes `print!` panic. Resetting to SIG_DFL makes the process exit
/// quietly on a broken pipe, like a conventional Unix tool.
fn reset_sigpipe() {
    unsafe {
        signal(SIGPIPE, SIG_DFL);
    }
}

extern "C" fn handle_signal(_sig: i32) {
    // Restoring the cursor here is async-signal-safe (a raw `write` syscall),
    // so the terminal is usable the instant Ctrl-C lands — even though the
    // process takes up to one sample window to actually unwind and exit.
    if theme::is_tty() {
        const SHOW: &[u8] = b"\x1b[?25h\x1b[0m";
        unsafe {
            write(1, SHOW.as_ptr().cast(), SHOW.len());
        }
    }
    RUNNING.store(false, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        signal(SIGINT, handle_signal as *const () as usize); // Ctrl-C
        signal(SIGTERM, handle_signal as *const () as usize);
    }
}

// ── Help ─────────────────────────────────────────────────────────────────────

/// `0.1.0 (built <ts>, <git>)` — the build-stamped version detail. `PM_GIT`
/// and `PM_BUILD_TIME` are injected by `build.rs`.
fn version_detail() -> String {
    format!(
        "{} (built {}, {})",
        env!("CARGO_PKG_VERSION"),
        env!("PM_BUILD_TIME"),
        env!("PM_GIT"),
    )
}

/// Top-level help, in the phonon section layout: NAME / USAGE / DESCRIPTION /
/// COMMANDS / GLOBAL OPTIONS / EXAMPLES / LEARN MORE / SUPPORT / COPYRIGHT.
fn write_usage(w: &mut impl Write) {
    let _ = writeln!(w, "NAME:");
    let _ = writeln!(
        w,
        "   power-monitor - command line for Apple Silicon power & performance monitoring"
    );
    let _ = writeln!(w, "   version {}", version_detail());
    let _ = writeln!(w);
    let _ = writeln!(w, "USAGE:");
    let _ = writeln!(w, "   power-monitor [OPTIONS] [COMMAND]");
    let _ = writeln!(w);
    let _ = writeln!(w, "DESCRIPTION:");
    let _ = writeln!(
        w,
        "   power-monitor reads power, temperature, fan RPM, CPU/GPU utilisation,"
    );
    let _ = writeln!(
        w,
        "   frequency, voltage, current, battery, and RAM/swap on Apple Silicon by"
    );
    let _ = writeln!(
        w,
        "   talking directly to AppleSMC, IOReport, and IOKit over FFI — no"
    );
    let _ = writeln!(w, "   subprocesses and no sudo for reads.");
    let _ = writeln!(w);
    let _ = writeln!(
        w,
        "   With no command it renders a live terminal dashboard."
    );
    let _ = writeln!(w);
    let _ = writeln!(w, "COMMANDS:");
    let _ = writeln!(w, "  pipe          Stream metrics to stdout as NDJSON");
    let _ = writeln!(
        w,
        "  serve         Serve JSON + Prometheus metrics over HTTP"
    );
    let _ = writeln!(
        w,
        "  collect       Aggregate many agents into one fleet dashboard"
    );
    let _ = writeln!(
        w,
        "  fan           Control fan speed: max | auto (requires root)"
    );
    let _ = writeln!(
        w,
        "  doctor        Run health checks on the monitoring subsystems"
    );
    let _ = writeln!(w, "  man           Print or install the man page");
    let _ = writeln!(
        w,
        "  completion    Generate shell completions (bash | zsh | fish)"
    );
    let _ = writeln!(
        w,
        "  help          Print this message or the help of the given subcommand(s)"
    );
    let _ = writeln!(w);
    let _ = writeln!(w, "GLOBAL OPTIONS:");
    let _ = writeln!(w, "      --no-color   Disable ANSI colors [env: NO_COLOR=]");
    let _ = writeln!(w, "  -h, --help       Print help");
    let _ = writeln!(w, "  -V, --version    Print version");
    let _ = writeln!(w);
    let _ = writeln!(w, "EXAMPLES:");
    let _ = writeln!(
        w,
        "   $ power-monitor                       # live dashboard"
    );
    let _ = writeln!(
        w,
        "   $ power-monitor pipe | jq             # stream NDJSON metrics"
    );
    let _ = writeln!(
        w,
        "   $ power-monitor pipe -s 10 -i 500     # 10 samples, 500 ms apart"
    );
    let _ = writeln!(
        w,
        "   $ power-monitor serve --bind 0.0.0.0  # HTTP + Prometheus exporter"
    );
    let _ = writeln!(
        w,
        "   $ power-monitor collect --tailnet     # fleet view across a tailnet"
    );
    let _ = writeln!(
        w,
        "   $ sudo power-monitor fan max          # pin fans to full"
    );
    let _ = writeln!(w);
    let _ = writeln!(w, "LEARN MORE:");
    let _ = writeln!(
        w,
        "   Use `power-monitor <command> --help` for details on any command."
    );
    let _ = writeln!(
        w,
        "   Run `power-monitor doctor` to verify subsystem access."
    );
    let _ = writeln!(
        w,
        "   Read the full docs at https://github.com/electricapp/power-monitor"
    );
    let _ = writeln!(w);
    let _ = writeln!(w, "SUPPORT:");
    let _ = writeln!(
        w,
        "   Report bugs at https://github.com/electricapp/power-monitor/issues"
    );
    let _ = writeln!(w);
    let _ = writeln!(w, "COPYRIGHT:");
    let _ = writeln!(w, "   (c) 2026 electricapp. Licensed MIT or Apache-2.0.");
}

/// Route `--help` / `help [command]` to the right usage text, on **stdout**.
fn print_help_for(sub: Option<&str>) {
    let mut out = std::io::stdout().lock();
    match sub {
        Some("pipe") => pipe_cmd::write_usage(&mut out),
        Some("serve") => serve_cmd::write_usage(&mut out),
        Some("collect") => collect_cmd::write_usage(&mut out),
        Some("fan") => fan_cmd::write_usage(&mut out),
        Some("doctor") => doctor_cmd::write_usage(&mut out),
        Some("man") => man_cmd::write_usage(&mut out),
        Some("completion") => completion_cmd::write_usage(&mut out),
        Some(other) => {
            let _ = writeln!(out, "No help topic for '{other}'.\n");
            write_usage(&mut out);
        }
        None => write_usage(&mut out),
    }
}

/// Levenshtein edit distance, for "did you mean" command suggestions.
fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Nearest known command within edit distance 2, if any.
fn suggest_command(input: &str) -> Option<&'static str> {
    const CMDS: [&str; 9] = [
        "pipe",
        "serve",
        "collect",
        "fan",
        "doctor",
        "man",
        "completion",
        "help",
        "version",
    ];
    CMDS.iter()
        .copied()
        .map(|c| (c, levenshtein(input, c)))
        .filter(|&(_, d)| d <= 2)
        .min_by_key(|&(_, d)| d)
        .map(|(c, _)| c)
}

// ── Main ─────────────────────────────────────────────────────────────────────

fn main() {
    // Behave like a normal Unix tool when a downstream pipe closes early.
    reset_sigpipe();

    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("pipe") => return pipe_cmd::run(&args[1..]),
        Some("serve") => return serve_cmd::run(&args[1..]),
        Some("collect") => return collect_cmd::run(&args[1..]),
        Some("fan") => return fan_cmd::run(&args[1..]),
        Some("doctor") => return doctor_cmd::run(&args[1..]),
        Some("man") => return man_cmd::run(&args[1..]),
        Some("completion") => return completion_cmd::run(&args[1..]),
        Some("help") | Some("-h") | Some("--help") => {
            // `help <command>` shows that command's help; otherwise top-level.
            let sub = if args[0] == "help" {
                args.get(1).map(String::as_str)
            } else {
                None
            };
            print_help_for(sub);
            return;
        }
        Some("-V") | Some("--version") => {
            println!("power-monitor {}", version_detail());
            return;
        }
        // A leading-dash token that isn't a known global flag — fall through
        // to the dashboard's own option parsing (it accepts --no-color).
        Some(s) if s.starts_with('-') => {}
        Some(unknown) => {
            eprintln!("error: unknown command: {unknown}");
            if let Some(sug) = suggest_command(unknown) {
                eprintln!("did you mean '{sug}'?");
            }
            eprintln!();
            write_usage(&mut std::io::stderr().lock());
            std::process::exit(2);
        }
        None => {} // fall through to TUI
    }

    // ── Bare dashboard: parse the handful of options it accepts. ──
    let mut no_color = false;
    for a in &args {
        match a.as_str() {
            "--no-color" => no_color = true,
            other => {
                eprintln!("error: unknown option for the dashboard: {other}");
                eprintln!("run 'power-monitor --help' for usage");
                std::process::exit(2);
            }
        }
    }

    // Restore the cursor and exit cleanly on Ctrl-C / SIGTERM.
    install_signal_handlers();
    dashboard::run(no_color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_command_finds_near_misses() {
        assert_eq!(suggest_command("pip"), Some("pipe"));
        assert_eq!(suggest_command("doctr"), Some("doctor"));
        assert_eq!(suggest_command("srve"), Some("serve"));
    }

    #[test]
    fn suggest_command_gives_up_on_nonsense() {
        assert_eq!(suggest_command("xyzzy"), None);
    }

    #[test]
    fn levenshtein_matches_known_distances() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("cat", "cat"), 0);
        assert_eq!(levenshtein("cat", "cut"), 1);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
    }
}
