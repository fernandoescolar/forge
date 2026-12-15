//! Command output, short: what reaches the agent of a command's output when the user turns
//! on "Lean command output" (see `thread::savers`). It goes for the commands Forge runs
//! (`run_command`) and the ones Claude runs itself that Forge's hook hands to Forge
//! ([`SHELL_ARG`], see [`crate::shell_guard`]). The user still sees all of it.
//!
//! First the noise every command makes (colors, progress bars redrawn on one line), then
//! what each kind of command says that the agent doesn't need (cargo's `Compiling` lines,
//! the tests that passed, git's hints, npm's deprecation warnings…), then lines repeated
//! or alike in long runs, and last, long output cut down to its start, its errors and
//! warnings, and its end.

use std::io::Read as _;

use regex::Regex;

/// `forge --agent-shell-lean <command, hex>`: runs a command the hook handed over and
/// prints its output the lean way.
pub const SHELL_ARG: &str = "--agent-shell-lean";

/// Put before a command (`FORGE_RAW=1 cargo build`), it runs as it is: all of its output.
pub const RAW_PREFIX: &str = "FORGE_RAW=1";

/// What was kept of an output.
#[derive(Debug, Clone, PartialEq)]
pub struct Lean {
    pub text: String,
    pub kept: usize,
    pub total: usize,
    /// What was left out, as "980 cargo progress lines".
    pub left_out: Vec<String>,
}

impl Lean {
    /// Whether anything was left out.
    pub fn cut(&self) -> bool {
        self.kept < self.total
    }

    /// The note that goes first: what was kept and left out.
    pub fn note(&self) -> String {
        let mut note = format!("(lean output: {} of {} lines", self.kept, self.total);
        if !self.left_out.is_empty() {
            note.push_str(&format!("; left out {}", self.left_out.join(", ")));
        }
        note.push(')');
        note
    }
}

/// A kind of line the agent doesn't need from a kind of command.
struct Noise {
    what: &'static str,
    line: &'static str,
}

/// The program and its subcommand, without what goes before (`FOO=1`, `rtk`, `npx`).
fn program(command: &str) -> (String, String) {
    let line = crate::shell_guard::parse(command);
    let words: Vec<&str> = line.segments.first().map(|s| s.words.iter().map(String::as_str).collect()).unwrap_or_default();
    let mut words = words.into_iter().skip_while(|w| w.contains('=') && !w.starts_with('-')).peekable();
    while words.peek().is_some_and(|w| matches!(crate::shell_guard::basename(w), "rtk" | "npx" | "pnpx" | "bunx" | "uv" | "poetry" | "time")) {
        let w = words.next().unwrap_or_default();
        // `uv run pytest`, `poetry run pytest`.
        if matches!(crate::shell_guard::basename(w), "uv" | "poetry") && words.peek() == Some(&"run") {
            words.next();
        }
    }
    let program = words.next().map(|w| crate::shell_guard::basename(w).to_string()).unwrap_or_default();
    // `python -m pytest`.
    let rest: Vec<&str> = words.collect();
    if program.starts_with("python") && rest.first() == Some(&"-m") {
        return (rest.get(1).copied().unwrap_or_default().to_string(), rest.get(2).copied().unwrap_or_default().to_string());
    }
    let sub = rest.into_iter().find(|w| !w.starts_with('-')).unwrap_or_default().to_string();
    (program, sub)
}

const PASSING: &str = "passing tests";

/// The noise of the command's kind.
fn noise_of(program: &str, sub: &str) -> Vec<Noise> {
    let n = |what, line| Noise { what, line };
    match program {
        "cargo" => {
            let mut noise = vec![n("cargo progress lines", r"^\s*(Compiling|Checking|Downloaded|Downloading|Fresh|Blocking|Updating|Locking|Adding|Removing|Packaging|Documenting|Unpacking|Installing|Fetching|Building)\b")];
            if matches!(sub, "test" | "nextest") {
                noise.push(n(PASSING, r"^test .* \.\.\. ok$|^\s*PASS \[|^running 0 tests$|^test result: ok\. 0 passed"));
                noise.push(n("test binary lines", r"^\s*(Running|Doc-tests) "));
            }
            noise
        }
        "go" => vec![n(PASSING, r"^\s*(=== (RUN|PAUSE|CONT)|--- PASS:)"), n("go download lines", r"^go: (downloading|finding|extracting) ")],
        "pytest" | "py.test" => vec![n(PASSING, r" PASSED(\s+\[\s*\d+%\])?$"), n("progress lines", r"^\S+\.py [.sxX]+\s*(\[\s*\d+%\])?$")],
        "jest" | "vitest" => vec![n(PASSING, r"^\s*(✓|√|PASS)\s")],
        "dotnet" => vec![
            n("restore lines", r"Determining projects to restore|All projects are up-to-date for restore|^\s*Restored "),
            n("build output paths", r" -> .*\.(dll|exe)$"),
            n(PASSING, r"^\s*Passed\s"),
        ],
        "npm" | "pnpm" | "yarn" | "bun" => {
            let mut noise = vec![n("deprecation warnings", r"(?i)^npm warn deprecated|^warning .* deprecated|WARN\s+deprecated"), n("progress lines", r"^(Progress: resolved|\[\d+/\d+\]|⠋|⠙|⠹|⠸|⠼|⠴|⠦|⠧|⠇|⠏)")];
            if matches!(sub, "test" | "t" | "run") {
                noise.push(n(PASSING, r"^\s*(✓|√|PASS)\s"));
            }
            noise
        }
        "git" => vec![n("git hints", r#"^\s*\(use "git [^"]*".*\)$|^\s*\(commit or discard .*\)$|^hint: "#), n("diff index lines", r"^index [0-9a-f]+\.\.[0-9a-f]+")],
        "docker" => vec![n("build progress lines", r"^#\d+ (CACHED|sha256:|resolve |transferring |DONE \d+\.\d+s|\[internal\])")],
        "mvn" | "gradle" | "gradlew" => vec![n("download lines", r"^(Downloading|Downloaded|Progress) "), n(PASSING, r"Tests run: \d+, Failures: 0, Errors: 0")],
        _ => vec![],
    }
}

/// Lines that say something went wrong: never left out.
fn important() -> Regex {
    Regex::new(r"(?i)\b(error|warning|warn|fail(ed|ure|s)?|panic(ked)?|exception|traceback|fatal|assert(ion)?)\b|✗|✘|×").expect("regex")
}

/// The lean `output` of `command` (its output alone, no status line).
pub fn filter(command: &str, output: &str) -> Lean {
    const KEEP_UNDER: usize = 150;
    const HEAD: usize = 15;
    const TAIL: usize = 40;
    const RUN: usize = 8;
    let ansi = Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(\x07|\x1b\\)|\x1b[()][A-Z0-9]").expect("regex");
    let output = ansi.replace_all(output, "");
    // A line a progress bar rewrote: as it was last.
    let lines: Vec<String> = output.lines().map(|l| l.rsplit('\r').find(|p| !p.trim().is_empty()).unwrap_or_default().trim_end().to_string()).collect();
    let total = lines.len();
    let important = important();
    let mut left_out: Vec<(&'static str, usize)> = Vec::new();
    let mut count = |what: &'static str, n: usize| match left_out.iter_mut().find(|(w, _)| *w == what) {
        Some((_, total)) => *total += n,
        None => left_out.push((what, n)),
    };

    // What this kind of command says that the agent doesn't need.
    let (program, sub) = program(command);
    // Warnings about the setup rather than the code, the same on every run, with the lines
    // that explain them: left out whole (cargo's about the workspace's manifest).
    let setup_warning = (program == "cargo").then(|| Regex::new(r"^warning: (unused workspace dependency|patch `|profile package spec|workspace \(manifest\) generated|unused manifest key)").expect("regex"));
    let mut in_setup_warning = false;
    let noise: Vec<(&'static str, Regex)> = noise_of(&program, &sub).into_iter().map(|n| (n.what, Regex::new(n.line).expect("noise regex"))).collect();
    let mut kept: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if let Some(re) = &setup_warning {
            if re.is_match(&line) {
                in_setup_warning = true;
                count("setup warnings", 1);
                continue;
            }
            // What explains it: indented, `-->`, `|`, `= note`, `help:`; it ends at the next message.
            let numbered = line.split_once('|').is_some_and(|(n, _)| !n.trim().is_empty() && n.trim().chars().all(|c| c.is_ascii_digit()));
            let explains = numbered || line.starts_with(' ') || line.starts_with('\t') || line.starts_with("help:") || line.starts_with("note:") || line.trim().is_empty();
            if in_setup_warning && explains {
                continue;
            }
            in_setup_warning = false;
        }
        if let Some((what, _)) = noise.iter().find(|(_, re)| re.is_match(&line)).filter(|_| !important.is_match(&line) || line.trim_start().starts_with("test ")) {
            count(what, 1);
            continue;
        }
        // One blank line between parts is enough.
        if line.trim().is_empty() && kept.last().is_none_or(|l: &String| l.trim().is_empty()) {
            continue;
        }
        kept.push(line);
    }

    // The same line again and again: once, with how many times.
    let mut deduped: Vec<String> = Vec::with_capacity(kept.len());
    let mut i = 0;
    while i < kept.len() {
        let mut j = i + 1;
        while j < kept.len() && kept[j] == kept[i] {
            j += 1;
        }
        deduped.push(if j - i > 1 { format!("{} (×{})", kept[i], j - i) } else { kept[i].clone() });
        i = j;
    }

    // Long runs of lines that start alike: the first, the last and how many between. Not
    // in listings, where each line is something the agent asked for (files, branches…).
    let listing = matches!(program.as_str(), "git" | "ls" | "tree" | "du" | "docker" | "kubectl") || (matches!(program.as_str(), "npm" | "pnpm" | "yarn" | "bun") && matches!(sub.as_str(), "ls" | "list" | "outdated"));
    let first_word = |l: &str| l.split_whitespace().next().unwrap_or_default().to_string();
    let mut runs: Vec<String> = Vec::with_capacity(deduped.len());
    let mut i = 0;
    while i < deduped.len() {
        let word = first_word(&deduped[i]);
        let mut j = i + 1;
        while !word.is_empty() && j < deduped.len() && first_word(&deduped[j]) == word && !important.is_match(&deduped[j]) {
            j += 1;
        }
        if j - i >= RUN && !listing && !important.is_match(&deduped[i]) {
            runs.push(deduped[i].clone());
            runs.push(format!("… {} more `{word}` lines …", j - i - 2));
            runs.push(deduped[j - 1].clone());
        } else {
            runs.extend(deduped[i..j].iter().cloned());
        }
        i = j;
    }

    // Long: its start, its errors and warnings, and its end.
    let mut out = runs;
    if out.len() > KEEP_UNDER {
        let n = out.len();
        let middle: Vec<String> = out[HEAD..n - TAIL].iter().filter(|l| important.is_match(l)).cloned().collect();
        let dropped = n - HEAD - TAIL - middle.len();
        let mut cut: Vec<String> = out[..HEAD].to_vec();
        cut.push(format!("… {dropped} lines left out; the errors and warnings among them follow …"));
        cut.extend(middle);
        cut.push("…".into());
        cut.extend(out[n - TAIL..].iter().cloned());
        out = cut;
    }
    let kept = out.len().min(total);
    Lean { text: out.join("\n"), kept, total, left_out: left_out.into_iter().map(|(what, n)| format!("{n} {what}")).collect() }
}

/// `run_command`'s answer (its status line first) the lean way.
pub fn reply(command: &str, reply: &str) -> String {
    let (status, body) = reply.split_once('\n').unwrap_or((reply, ""));
    let lean = filter(command, body);
    if !lean.cut() {
        return format!("{status}\n{}", lean.text).trim_end().to_string();
    }
    format!("{status}\n{} The user sees all of it.\n{}", lean.note(), lean.text)
}

/// The commands the hook hands to Forge to run the lean way: ones whose output is long and
/// mostly noise, that only read or check (Claude runs them without asking, as it would the
/// test runs Forge's tools take): one program, no chaining, pipes or redirections.
pub fn worth_it(command: &str) -> bool {
    let command = command.trim();
    if command.starts_with(RAW_PREFIX) || command.contains("<<") || command.ends_with('&') {
        return false;
    }
    let line = crate::shell_guard::parse(command);
    let [segment] = line.segments.as_slice() else { return false };
    if !line.nested.is_empty() || !segment.inputs.is_empty() || segment.outputs.iter().any(|o| crate::shell_guard::names_file(o)) {
        return false;
    }
    let (program, sub) = program(command);
    match program.as_str() {
        "cargo" => matches!(sub.as_str(), "build" | "b" | "check" | "c" | "clippy" | "test" | "t" | "nextest" | "tree" | "doc" | "bench"),
        "go" => matches!(sub.as_str(), "build" | "test" | "vet"),
        "dotnet" => matches!(sub.as_str(), "build" | "test" | "restore"),
        "npm" | "pnpm" | "yarn" | "bun" => matches!(sub.as_str(), "test" | "t" | "ls" | "list" | "outdated" | "audit"),
        "pytest" | "py.test" | "jest" | "vitest" | "tsc" | "eslint" | "mypy" | "ruff" => true,
        "mvn" | "gradle" | "gradlew" => matches!(sub.as_str(), "test" | "compile" | "build" | "verify" | "dependencies"),
        "git" => matches!(sub.as_str(), "status" | "diff" | "log" | "show" | "branch" | "stash" | "remote" | "fetch"),
        "docker" => matches!(sub.as_str(), "ps" | "images" | "logs" | "build"),
        "kubectl" => matches!(sub.as_str(), "get" | "describe" | "logs"),
        "ls" | "tree" | "du" | "make" => program != "make" || matches!(sub.as_str(), "test" | "check" | "build" | ""),
        _ => false,
    }
}

/// The command that runs `command` lean, with `exe` (this Forge).
pub fn shell_command(exe: &std::path::Path, command: &str) -> String {
    let hex: String = command.bytes().map(|b| format!("{b:02x}")).collect();
    format!("\"{}\" {SHELL_ARG} {hex}", exe.display())
}

/// The command a [`shell_command`] runs, as the user reads it.
pub fn describe(command: &str) -> Option<String> {
    let hex = command.split(' ').skip_while(|w| *w != SHELL_ARG).nth(1)?;
    (hex.len() % 2 == 0).then_some(())?;
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect();
    String::from_utf8(bytes?).ok()
}

/// Runs a command the hook handed over (`args`: the command, hex) in a shell, and prints
/// its output, stdout and stderr together, the lean way; the command's exit code. All of
/// it is kept in a file the note names.
pub fn run_shell(args: &[String]) -> i32 {
    let Some(command) = args.first().and_then(|hex| describe(&format!("{SHELL_ARG} {hex}"))) else {
        eprintln!("usage: forge {SHELL_ARG} <command, hex>");
        return 2;
    };
    let mut child = match shell(&command).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("Forge couldn't run `{command}`: {e}. Run it again with {RAW_PREFIX} in front.");
            return 1;
        }
    };
    let mut output = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut output);
    }
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    let output = String::from_utf8_lossy(&output);
    let lean = filter(&command, &output);
    if lean.cut() {
        let kept_in = save(&output);
        let all = match kept_in {
            Some(path) => format!(" All of it is in {}, or run it again with {RAW_PREFIX} in front.", path.display()),
            None => format!(" For all of it, run it again with {RAW_PREFIX} in front."),
        };
        println!("{}{all}\n{}", lean.note(), lean.text);
    } else {
        println!("{}", lean.text);
    }
    code
}

/// `command` in the user's shell, stderr into stdout.
fn shell(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        let mut c = std::process::Command::new("cmd");
        c.arg("/C").arg(format!("{command} 2>&1"));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(format!("exec 2>&1\n{command}"));
        c
    }
}

/// Keeps a whole output in a file of its own; where.
fn save(output: &str) -> Option<std::path::PathBuf> {
    let dir = std::env::temp_dir().join("forge-lean");
    std::fs::create_dir_all(&dir).ok()?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
    let path = dir.join(format!("{stamp}-{}.log", std::process::id()));
    std::fs::write(&path, output).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_program_under_wrappers() {
        assert_eq!(program("cargo test -p a"), ("cargo".into(), "test".into()));
        assert_eq!(program("RUST_LOG=1 rtk cargo build"), ("cargo".into(), "build".into()));
        assert_eq!(program("python3 -m pytest tests/a.py"), ("pytest".into(), "tests/a.py".into()));
        assert_eq!(program("uv run pytest -x"), ("pytest".into(), "".into()));
        assert_eq!(program("npx vitest run"), ("vitest".into(), "run".into()));
    }

    #[test]
    fn leaves_out_what_each_command_says_for_nothing() {
        let mut out = String::new();
        for i in 0..30 {
            out.push_str(&format!("   Compiling crate{i} v0.1.0\n"));
        }
        out.push_str("    Finished `test` profile\n     Running unittests src/lib.rs\n\nrunning 3 tests\n");
        out.push_str("test a ... ok\ntest b ... ok\ntest c ... FAILED\n\nfailures:\n    c: assertion failed\n\ntest result: FAILED. 2 passed; 1 failed\n");
        let lean = filter("cargo test", &out);
        assert!(!lean.text.contains("Compiling") && !lean.text.contains("test a ... ok"), "{}", lean.text);
        assert!(lean.text.contains("test c ... FAILED") && lean.text.contains("assertion failed") && lean.text.contains("test result: FAILED"), "{}", lean.text);
        assert_eq!(lean.left_out, vec!["30 cargo progress lines", "1 test binary lines", "2 passing tests"]);
        assert!(lean.note().starts_with("(lean output: "), "{}", lean.note());

        let manifest = "warning: unused workspace dependency `axum`\n  --> Cargo.toml:37:1\n   |\n37 | axum = \"0.8\"\n   = note: set to warn\nhelp: consider removing it\nwarning: patch `cpal` was not used in the crate graph\nhelp: Check that the patched package\n      with the requirements.\nwarning: unused variable: `x`\n --> src/a.rs:3:9\n    Finished `dev` profile\n";
        let lean = filter("cargo build", manifest);
        assert_eq!(lean.text, "warning: unused variable: `x`\n --> src/a.rs:3:9\n    Finished `dev` profile", "the code's warnings stay");
        assert_eq!(lean.left_out, vec!["2 setup warnings"]);

        let status = "On branch main\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n  (use \"git restore <file>...\" to discard changes in working directory)\n\tmodified:   a.rs\n";
        let lean = filter("git status", status);
        assert_eq!(lean.text, "On branch main\nChanges not staged for commit:\n\tmodified:   a.rs");
        // A listing: every line is something asked for.
        let many: String = (0..20).map(|i| format!("\tmodified:   f{i}.rs\n")).collect();
        assert_eq!(filter("git status", &many).kept, 20);

        let go = "=== RUN   TestA\n--- PASS: TestA (0.00s)\n=== RUN   TestB\n--- FAIL: TestB (0.00s)\n    b_test.go:9: want 1\nFAIL\n";
        let lean = filter("go test ./...", go);
        assert_eq!(lean.text, "--- FAIL: TestB (0.00s)\n    b_test.go:9: want 1\nFAIL");
    }

    #[test]
    fn cleans_any_output() {
        let mut out = String::from("\x1b[32mstarting\x1b[0m\n");
        for i in 0..20 {
            out.push_str(&format!("fetch item{i}\n"));
        }
        out.push_str("progress 10%\rprogress 100%\nsame\nsame\nsame\nerror: it broke\n");
        let lean = filter("./build.sh", &out);
        assert!(lean.text.starts_with("starting\nfetch item0\n… 18 more `fetch` lines …\nfetch item19\nprogress 100%\nsame (×3)\nerror: it broke"), "{}", lean.text);
        let mut long = String::new();
        for i in 0..400 {
            long.push_str(&if i == 200 { "warning: unused".to_string() } else { format!("{i} line") });
            long.push('\n');
        }
        let lean = filter("./x", &long);
        assert!(lean.text.contains("0 line") && lean.text.contains("warning: unused") && lean.text.contains("399 line") && !lean.text.contains("\n100 line"), "{}", lean.text);
        assert_eq!(reply("echo", "Exit code 0.\nok"), "Exit code 0.\nok");
    }

    #[test]
    fn hands_over_only_noisy_commands_that_only_check() {
        for yes in ["cargo build", "cargo build 2>&1", "cargo test -p forge", "git status", "npm test", "pytest -x", "python -m pytest", "dotnet build", "go test ./...", "ls -la"] {
            assert!(worth_it(yes), "{yes}");
        }
        for no in ["cargo build > log", "cargo build && cargo test", "git commit -m x", "npm install", "rm -rf x", "cd a", "FORGE_RAW=1 cargo build", "cargo build | tail", "make deploy", "cargo run &"] {
            assert!(!worth_it(no), "{no}");
        }
        let exe = std::path::Path::new("/Apps/forge");
        let wrapped = shell_command(exe, "cargo test -p 'a b'");
        assert_eq!(describe(&wrapped).as_deref(), Some("cargo test -p 'a b'"));
    }

    #[cfg(unix)]
    #[test]
    fn runs_a_command_lean() {
        let hex: String = "printf 'a\\nb\\n'; exit 3".bytes().map(|b| format!("{b:02x}")).collect();
        assert_eq!(run_shell(&[hex]), 3);
    }
}
